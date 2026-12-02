//! The native CMS kernel: `build_cms_kernel` and the endpoints it composes.
//! Compiled only off wasm (it links the SPARQL/fs stack); the browser speaks the
//! wire codec in [`crate::wire_client`] instead.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use ikigai_core::{
    ArgRef, ArgSpec, Description, Endpoint, EndpointSpace, Error, Exact, Fallback, FnEndpoint,
    Invocation, Iri, Kernel, ReprType, Representation, Request, Result, Space, UriTemplate, Verb,
};
use ikigai_fn::html::{html_text, json_attr, url_segment};

/// The default bookmarks file, as a path within the CMS source jail (`urn:cms:src:*`,
/// relative to the jail root). Overridable via the `bookmarks` config key / `--bookmarks`.
const DEFAULT_BOOKMARKS: &str = "old-org/pinboard-bookmarks.org";

/// The datatype IRIs the ArgSpecs name. Every by-value input declares one, so the action
/// manifold (`urn:kernel:actions`) and `urn:kernel:validate` know each scalar's shape —
/// `ikigai-conformance`'s ARGSPECS check holds every endpoint here to it.
pub(crate) const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
pub(crate) const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
/// An input whose value is a resource IRI (the subject a tag rides on).
pub(crate) const RDFS_RESOURCE: &str = "http://www.w3.org/2000/01/rdf-schema#Resource";
/// The bare media types the faces declare (`ikigai-conformance` compares outputs bare; the
/// served type carries `;charset=utf-8`).
pub(crate) const TURTLE: &str = "text/turtle";
pub(crate) const HTML: &str = "text/html";

/// The fs jail's scopes, declared on every resource derived from it — and on every Sink that
/// writes a file. `cms_spaces_with` binds the jail itself (an `ikigai_fs::FileEndpoint`, which
/// enforces `urn:cap:fs:read:*` per path), so this crate IS the host and knows the gate its
/// graph bottoms out in. Declaring it makes the kernel's pre-dispatch floor refuse a caller
/// holding no fs grant at the graph or the view, with a typed `Denied`, instead of the same
/// refusal surfacing from the file read three sub-resolutions down — and it stops the manifold
/// over-offering the room to the public (empty) ceiling. The wildcard form means "holds SOME
/// grant under this prefix"; the per-path ACL stays the file endpoint's. The server's
/// entitlement (`urn:cap:fs:read:<src_dir>`) satisfies the read floor; the Sinks are issued
/// under root after the signed-in check, so nothing the room does today is refused by it.
///
/// The same read floor gates the resources that read a PRIVATE file with `std::fs` rather than
/// through the jail: the four tag/link overlays, the link-check status, the review and the purge
/// prompts. Nothing else stood in front of those, so with no declaration the public ceiling read
/// them over `/r/`. The wildcard is the honest grain for them too — they are file reads, and the
/// floor cannot name a path a module's own ACL would — and it is the grain every live session
/// already holds, so gating them needs no new grant on any credential.
pub(crate) const FS_READ: &str = "urn:cap:fs:read:*";
pub(crate) const FS_WRITE: &str = "urn:cap:fs:write:*";

/// Refuse a verb `description` does not declare, before the endpoint does anything.
///
/// The kernel's floor gates each DECLARED verb by that verb's `requires`; a verb with no spec has
/// no requirement and passes the floor, and an endpoint that never looks at
/// `inv.request.verb` then serves it as though it were the one it meant. That is how a
/// `Source` — all the HTTP face's `/r/` ever issues — ran `urn:cms:tag-approve`'s write for a
/// visitor holding nothing, and how an `Exists` over the wire would read an overlay its Source
/// gates. So every endpoint the serving kernel binds calls this first, against its own
/// description, and declarations stay the whole contract: what is not declared is not served.
/// `Meta` never reaches `invoke` (the kernel renders the description itself).
pub(crate) fn serves(inv: &Invocation<'_>, description: &Description) -> Result<()> {
    let verb = inv.request.verb;
    if description
        .action_specs()
        .iter()
        .any(|spec| spec.verb == verb)
    {
        return Ok(());
    }
    Err(Error::Endpoint(format!(
        "`{}` does not serve {verb:?}",
        inv.request.target.as_str()
    )))
}

/// The stylesheets `urn:cms:style:{name}` serves — the closed set `stylesheet` matches on,
/// declared as the binding's `one_of` so the manifold can enumerate them.
const STYLE_NAMES: [&str; 7] = [
    "catalog", "mosaic", "agenda", "tags", "recent", "types", "review",
];
/// The card themes a view accepts as `style=` (the index/trail/review stylesheets are not
/// card themes — `card_style` falls back to `catalog` for anything else).
const CARD_STYLES: [&str; 3] = ["catalog", "mosaic", "agenda"];
/// The content kinds `cms_class` knows — the closed set a `type` scope or binding accepts.
const KINDS: [&str; 3] = ["book", "bookmark", "presentation"];

/// The by-value inputs every paged card view shares (`style`, `dir`, `offset`), declared
/// once so the three views cannot drift from `card_style` / `dir_arg` / `page_offset`.
fn card_view_inputs(description: Description) -> Description {
    description
        .input(
            ArgSpec::new("style")
                .summary("the card theme")
                .class(XSD_STRING)
                .one_of(CARD_STYLES)
                .default_value("catalog"),
        )
        .input(
            ArgSpec::new("dir")
                .summary("sort direction by title")
                .class(XSD_STRING)
                .one_of(["asc", "desc"])
                .default_value("asc"),
        )
        .input(
            ArgSpec::new("offset")
                .summary("the page start (0 = first page; a page is 60 resources)")
                .class(XSD_INTEGER)
                .default_value("0"),
        )
        .output(HTML)
        .requires(FS_READ)
}

/// Compose the CMS kernel over `src_dir` (the jail root for `urn:cms:src:*`) and an
/// optional Zotero library (`My Library.rdf`) whose books join the same graph.
///
/// Binds:
/// - `urn:cms:src:{path}` — CMS source files, jailed to `src_dir`, read fresh on every
///   resolution (they are written outside the kernel and nothing watches them).
/// - `urn:cms:src:zotero` — the Zotero RDF library (if configured), served as
///   RDF/XML with an injected base so its relative IRIs resolve.
/// - `urn:cms:graph:bookmarks` — bookmarks as Turtle (org → [`ikigai_cms`]).
/// - `urn:cms:graph:books` — Zotero books normalized onto the CMS axis (a SPARQL
///   CONSTRUCT: `cms:Book`, `dc:title`, `dc:creator`, slugged `dc:subject`, and an
///   Open Library lookup as `dc:identifier` so a book renders like a bookmark).
/// - `urn:cms:graph` — the whole CMS: bookmarks ⊕ books, what SPARQL points at.
/// - `urn:sparql:{select,ask,describe,construct}` — SPARQL over `graph=<uri>`.
///
/// The no-config form: the tag overlays come from the ikigai data home, so it errors with
/// the same `"HOME is not set"` `crate::config::load` uses when there is none. Callers that
/// know where the overlays live pass them to [`build_cms_kernel_with`] and cannot fail here.
pub fn build_cms_kernel(
    src_dir: PathBuf,
    zotero: Option<PathBuf>,
) -> std::result::Result<Kernel, String> {
    Ok(build_cms_kernel_with(
        src_dir,
        zotero,
        None,
        None,
        crate::tagstore::TagPaths::default_home().ok_or("HOME is not set")?,
        None,
    ))
}

/// [`build_cms_kernel`] plus lectern presentations (`urn:cms:graph:presentations`): the
/// decks under the configured root join the graph as `cms:Presentation` resources. `None`
/// = no decks. `bookmarks` overrides the bookmarks file sub-path (relative to the jail
/// root); `None` uses the private `DEFAULT_BOOKMARKS`. `tags` names the overlay store the tag
/// endpoints read and write.
pub fn build_cms_kernel_with(
    src_dir: PathBuf,
    zotero: Option<PathBuf>,
    presentations: Option<crate::presentations::Presentations>,
    bookmarks: Option<String>,
    tags: crate::tagstore::TagPaths,
    linkstatus: Option<PathBuf>,
) -> Kernel {
    Kernel::new(Arc::new(Fallback::new(cms_spaces_with(
        src_dir,
        zotero,
        presentations,
        bookmarks,
        tags,
        linkstatus,
    ))))
}

/// The spaces the CMS kernel is composed of, exposed so a maintenance kernel can add HTTP
/// (link-checking) alongside the same graph. See [`build_cms_kernel`] for the bindings, and
/// for why the no-config form can fail.
pub fn cms_spaces(
    src_dir: PathBuf,
    zotero: Option<PathBuf>,
) -> std::result::Result<Vec<Arc<dyn Space>>, String> {
    Ok(cms_spaces_with(
        src_dir,
        zotero,
        None,
        None,
        crate::tagstore::TagPaths::default_home().ok_or("HOME is not set")?,
        None,
    ))
}

/// [`cms_spaces`] plus the presentations config, an optional bookmarks sub-path override,
/// and the tag-overlay store paths.
pub fn cms_spaces_with(
    src_dir: PathBuf,
    zotero: Option<PathBuf>,
    presentations: Option<crate::presentations::Presentations>,
    bookmarks: Option<String>,
    tags: crate::tagstore::TagPaths,
    linkstatus: Option<PathBuf>,
) -> Vec<Arc<dyn Space>> {
    // The CMS source jail: real files, read THROUGH the kernel, never with std::fs.
    //
    // UNCACHED, deliberately. This comment used to say "cacheable + watched", and nothing
    // watched: the bookmarks file is written OUTSIDE the kernel (org-capture, a Dropbox sync),
    // so a cached read was served until a restart. Worse than stale, it was destructive — the
    // purge and the per-card remove struck that cached copy and wrote it back over the edit,
    // and backed up the same stale copy. ikigai-fs's own rule for `.cacheable()` is a root
    // written through ikigai, and this one is not. The cost was measured (release build, a
    // 2.1 MB / 11k-bookmark synthetic org file shaped like the live one, no books): the
    // bookmarks graph re-reads and re-transrepts the file on each read (~0.03 ms → ~11 ms), a
    // union read goes ~0.3 ms → 60-95 ms (the `cms:Bookmark` typing CONSTRUCT re-runs), a tag
    // view ~105-140 ms → 225-320 ms, the tag index ~50-75 ms → 105-140 ms: about 2× on a page,
    // less in the live room, where the cached books parse adds the same constant to both. A
    // watcher that cuts `urn:cms:src:{path}` can earn the cache back; until one exists, a fresh
    // read is the only correct one.
    let src = EndpointSpace::new().bind(
        UriTemplate::parse("urn:cms:src:{path}").expect("valid template"),
        ikigai_fs::FileEndpoint::new(src_dir),
    );
    // The Zotero library source (its filename has a space, so it can't ride the
    // `urn:cms:src:{path}` template — a dedicated binding, present only if configured).
    let mut zotero_space = EndpointSpace::new();
    if let Some(path) = zotero {
        zotero_space = zotero_space.bind(Exact::new("urn:cms:src:zotero"), ZoteroSource(path));
    }
    // Deck files, read THROUGH the kernel (`urn:cms:deck:{path}`, rooted at the presentations
    // dir) so the presentations graph is golden-threaded + capability-gated on them, not a raw
    // std::fs read; and the deck listing (`urn:cms:decks`), the one walk of the deck tree, so
    // which decks exist rides a thread too (ledger #286). Both cacheable: the threads are cut
    // by the `DeckWatch` a serving host runs over the same root. Bound only when a
    // presentations root is configured.
    let mut deck_space = EndpointSpace::new();
    if let Some(cfg) = &presentations {
        deck_space = deck_space
            .bind(
                Exact::new(crate::presentations::DECKS_IRI),
                crate::presentations::DeckListing {
                    root: cfg.root.clone(),
                },
            )
            .bind(
                // ikigai-fs decodes the `path` binding itself (0.7), in its one spelling,
                // which `presentations::deck_file_name` writes. The decoding wrapper that sat
                // here before handed it a raw space, which it refuses.
                UriTemplate::parse("urn:cms:deck:{path}").expect("valid template"),
                ikigai_fs::FileEndpoint::new(cfg.root.clone()).cacheable(),
            );
    }
    // The graph resources: bookmarks, books, and their union (what SPARQL points at).
    // In ikigai-fs's one spelling of a path (0.7 decodes the binding itself and refuses any
    // other), so a configured path with a space or a non-ASCII name names the file it says.
    let bookmarks_src = format!(
        "urn:cms:src:{}",
        ikigai_fs::encode_file_path(bookmarks.as_deref().unwrap_or(DEFAULT_BOOKMARKS))
    );
    // The purge writes the same bookmarks resource; keep its IRI before BookmarkGraph consumes it.
    #[cfg(feature = "maintenance")]
    let bookmarks_src_purge = bookmarks_src.clone();
    let graph = EndpointSpace::new()
        .bind(
            Exact::new("urn:cms:graph:bookmarks"),
            BookmarkGraph { src: bookmarks_src },
        )
        .bind(Exact::new("urn:cms:graph:books"), BooksGraph)
        .bind(
            Exact::new("urn:cms:graph:zotero-links"),
            ZoteroLinksGraph { tags: tags.clone() },
        )
        .bind(
            Exact::new("urn:cms:graph:presentations"),
            crate::presentations::PresentationsGraph {
                config: presentations,
            },
        )
        .bind(
            Exact::new("urn:cms:graph:tags-approved"),
            ApprovedGraph { tags: tags.clone() },
        )
        .bind(
            Exact::new("urn:cms:graph:suggestions"),
            SuggestionsGraph { tags: tags.clone() },
        )
        .bind(
            Exact::new("urn:cms:graph:dismissed"),
            DismissedGraph { tags: tags.clone() },
        )
        .bind(
            Exact::new("urn:cms:tag-approve"),
            TagApprove { tags: tags.clone() },
        )
        .bind(Exact::new("urn:cms:tag-reject"), TagReject { tags })
        .bind(Exact::new("urn:cms:graph"), CmsGraph);
    // The reading-room views — each IS a query, rendered as an htmx HTML fragment:
    // `urn:cms:view:{tag}` (cards for a tag), `urn:cms:search` (cards whose title
    // matches `q`), `urn:cms:tags` (the clickable tag index).
    let views = EndpointSpace::new()
        .bind(
            UriTemplate::parse("urn:cms:view:{tag}").expect("valid template"),
            TagView,
        )
        .bind(Exact::new("urn:cms:search"), SearchView)
        .bind(Exact::new("urn:cms:tags"), TagsIndex)
        .bind(
            UriTemplate::parse("urn:cms:type:{type}").expect("valid template"),
            TypeView,
        )
        .bind(Exact::new("urn:cms:types"), TypesIndex);
    // The reading-room stylesheets: `urn:cms:style:{name}` → an XSLT resource. The view
    // resolves one to render the graph, so the room restyles by naming a different one
    // (renderers are resources). Three ship embedded; a deployment can layer an fs
    // override for user-supplied themes.
    let styles = EndpointSpace::new().bind(
        UriTemplate::parse("urn:cms:style:{name}").expect("valid template"),
        FnEndpoint::new("cms-style", stylesheet).with_description(
            Description::new("cms-style")
                .summary(
                    "A reading-room stylesheet (XSLT) by name: the three card themes \
                     (catalog, mosaic, agenda) and the index, trail, type and review \
                     renderers. Embedded at build time — a pure function of the name.",
                )
                .verb(Verb::Source)
                .input(
                    ArgSpec::new("name")
                        .binding()
                        .summary("the stylesheet name (the `{name}` of `urn:cms:style:{name}`)")
                        .class(XSD_STRING)
                        .one_of(STYLE_NAMES),
                )
                .output("application/xslt+xml"),
        ),
    );

    #[allow(unused_mut)]
    let mut spaces = vec![
        // Before `src`: the exact `urn:cms:src:zotero` must win over the `urn:cms:src:{path}`
        // template (which would otherwise match it with path=`zotero`).
        Arc::new(zotero_space) as Arc<dyn Space>,
        Arc::new(deck_space) as Arc<dyn Space>,
        Arc::new(src) as Arc<dyn Space>,
        Arc::new(graph) as Arc<dyn Space>,
        Arc::new(views) as Arc<dyn Space>,
        Arc::new(styles) as Arc<dyn Space>,
        Arc::new(ikigai_cms::space()) as Arc<dyn Space>,
        Arc::new(ikigai_sparql::space()) as Arc<dyn Space>,
        // urn:xslt:transform — the view pipes its CONSTRUCT'd RDF/XML through a stylesheet.
        Arc::new(ikigai_xslt::space()) as Arc<dyn Space>,
    ];
    // The link-check status indicator (`urn:cms:linkstatus`) — a file-backed HTML fragment the room
    // htmx-polls for the running/last-run state. Present only when the maintenance stack is
    // compiled in (it shares that status format); it does no network, so it's safe in the serving
    // kernel.
    // No configured path and no data home ⇒ there is no status file, so these views are not
    // bound at all. That is the honest reading of "nowhere to look": binding them on a
    // working-directory-relative path is the failure this replaces — the room would poll a
    // status no pass will ever write, and see "no data" rather than an error.
    #[cfg(feature = "maintenance")]
    let Some(status_path) = linkstatus.or_else(crate::maintenance::default_status_file) else {
        return spaces;
    };
    #[cfg(not(feature = "maintenance"))]
    let _ = linkstatus;
    #[cfg(feature = "maintenance")]
    spaces.push(Arc::new(
        EndpointSpace::new()
            .bind(
                Exact::new("urn:cms:linkstatus"),
                crate::maintenance::LinkStatusView {
                    status_path: status_path.clone(),
                },
            )
            // urn:cms:review — the suggested-deletes review, rendered via urn:cms:style:review.
            .bind(
                Exact::new("urn:cms:review"),
                crate::maintenance::ReviewView {
                    status_path: status_path.clone(),
                },
            )
            // urn:cms:purge — the reviewed removal of the definitively-dead `gone` set.
            .bind(
                Exact::new("urn:cms:purge"),
                crate::maintenance::PurgeView {
                    set: crate::maintenance::RemovalSet::Gone,
                    bak_iri: format!("{bookmarks_src_purge}.bak"),
                    bookmarks_iri: bookmarks_src_purge.clone(),
                    status_path: status_path.clone(),
                },
            )
            // urn:cms:purge-domains — the reviewed removal of the confirmed-NXDOMAIN set. Its own
            // set (not folded into `gone`) because a name gone from DNS is different evidence from
            // a 404 on a live server, and the bulk button has to say which one it means.
            .bind(
                Exact::new("urn:cms:purge-domains"),
                crate::maintenance::PurgeView {
                    set: crate::maintenance::RemovalSet::NxDomain,
                    bak_iri: format!("{bookmarks_src_purge}.domains.bak"),
                    bookmarks_iri: bookmarks_src_purge.clone(),
                    status_path: status_path.clone(),
                },
            )
            // urn:cms:purge-unreachable — the reviewed removal of the durably-unreachable set (its
            // own backup file so it doesn't clobber the `gone` purge's backup).
            .bind(
                Exact::new("urn:cms:purge-unreachable"),
                crate::maintenance::PurgeView {
                    set: crate::maintenance::RemovalSet::DurableUnreachable,
                    bak_iri: format!("{bookmarks_src_purge}.unreach.bak"),
                    bookmarks_iri: bookmarks_src_purge.clone(),
                    status_path: status_path.clone(),
                },
            )
            // The per-card decisions on a single link — the one-offs the classes can't cover.
            .bind(
                Exact::new("urn:cms:link-remove"),
                crate::maintenance::LinkAction {
                    decision: crate::maintenance::LinkDecision::Remove,
                    bak_iri: format!("{bookmarks_src_purge}.one.bak"),
                    bookmarks_iri: bookmarks_src_purge.clone(),
                    status_path: status_path.clone(),
                },
            )
            .bind(
                Exact::new("urn:cms:link-keep"),
                crate::maintenance::LinkAction {
                    decision: crate::maintenance::LinkDecision::Keep,
                    bak_iri: format!("{bookmarks_src_purge}.one.bak"),
                    bookmarks_iri: bookmarks_src_purge,
                    status_path,
                },
            ),
    ) as Arc<dyn Space>);
    spaces
}

/// `urn:cms:style:{name}` — a reading-room stylesheet (XSLT), keyed on the confirmed
/// oxigraph RDF/XML shape and authored to xrust's subset (no attribute value templates,
/// no string functions — tags are repeated `dc:subject` elements). Colors come from the
/// host page's CSS variables, so a theme stays light/dark aware.
fn stylesheet(inv: &Invocation<'_>) -> Result<Representation> {
    let name = inv
        .bindings
        .get("name")
        .map(|s| s.to_string())
        .unwrap_or_default();
    let xsl =
        style_source(&name).ok_or_else(|| Error::Endpoint(format!("no stylesheet `{name}`")))?;
    Ok(Representation::new(
        ReprType::new("application/xslt+xml").with_param("charset", "utf-8"),
        xsl.into_bytes(),
    )
    .cacheable())
}

/// A view stylesheet as it is authored in `styles/`, before the shared templates are spliced in.
fn authored_style(name: &str) -> Option<&'static str> {
    Some(match name {
        "catalog" => include_str!("../styles/catalog.xsl"),
        "mosaic" => include_str!("../styles/mosaic.xsl"),
        "agenda" => include_str!("../styles/agenda.xsl"),
        // The tag index renders SPARQL-results XML (not the card RDF/XML), so it's a
        // distinct stylesheet not offered as a card theme.
        "tags" => include_str!("../styles/tags.xsl"),
        // The recency trail renders a small session-supplied doc (urn:cms:recent#), not
        // graph data — also a distinct stylesheet, not a card theme.
        "recent" => include_str!("../styles/recent.xsl"),
        // The type index renders SPARQL-results XML (kinds + counts) — like tags.
        "types" => include_str!("../styles/types.xsl"),
        // The suggested-deletes review renders a server-supplied doc (urn:cms:review#).
        "review" => include_str!("../styles/review.xsl"),
        _ => return None,
    })
}

/// The stylesheet `urn:cms:style:{name}` serves: the authored view with every template of
/// `styles/links.xsl` (the room's shared rules, such as `safe-link`) spliced in before its
/// closing tag. Spliced rather than `xsl:include`d because the XSLT engine resolves no include
/// (ikigai-xslt hands xrust a resolver that answers nothing), and one copy of the rule is the
/// point: a view calls it with `xsl:call-template`.
fn style_source(name: &str) -> Option<String> {
    const CLOSE: &str = "</xsl:stylesheet>";
    let view = authored_style(name)?;
    let shared = include_str!("../styles/links.xsl");
    let templates = &shared[shared.find("<xsl:template")?..shared.rfind(CLOSE)?];
    let at = view.rfind(CLOSE)?;
    Some(format!("{}{templates}{}", &view[..at], &view[at..]))
}

/// The body of every `<style>` element the room's stylesheets emit, one per stylesheet
/// `urn:cms:style:{name}` serves: what a browser hashes to decide whether a `style-src` hash
/// admits it. Read from the authored text, which the XSLT engine copies through unchanged (a test
/// renders each view and compares).
///
/// ```
/// let blocks = ikigai_cms_web::style_blocks();
/// assert_eq!(blocks.len(), 7);
/// assert!(blocks.iter().all(|css| css.contains(".cms-") && !css.contains("<")));
/// ```
pub fn style_blocks() -> Vec<&'static str> {
    let mut blocks = Vec::new();
    for name in STYLE_NAMES {
        let mut rest = authored_style(name).unwrap_or_default();
        while let Some(open) = rest.find("<style>") {
            rest = &rest[open + "<style>".len()..];
            let Some(close) = rest.find("</style>") else {
                break;
            };
            blocks.push(&rest[..close]);
            rest = &rest[close..];
        }
    }
    blocks
}

/// `urn:cms:graph:bookmarks` — assemble the bookmark graph. Reads the org bookmarks file
/// through the kernel and transrepts it to Turtle. Marked cacheable, because it is a pure
/// function of the file — but its EFFECTIVE expiry is the source's, and the jail is uncached
/// (see `cms_spaces_with`), so today every read re-derives. A watcher on the jail would make
/// it cached again without touching this endpoint.
struct BookmarkGraph {
    /// The `urn:cms:src:{path}` IRI of the bookmarks org file (configurable via
    /// `CMS_BOOKMARKS`; defaults to [`DEFAULT_BOOKMARKS`]).
    src: String,
}

#[async_trait]
impl Endpoint for BookmarkGraph {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let iri = Iri::parse(&self.src)
            .map_err(|e| Error::Endpoint(format!("bad bookmarks IRI: {e}")))?;
        let src = inv.source(&iri).await?;
        let text = std::str::from_utf8(&src.bytes)
            .map_err(|e| Error::Endpoint(format!("bookmark source is not UTF-8: {e}")))?;
        let turtle = ikigai_cms::bookmarks_to_turtle(text);
        Ok(Representation::new(
            ReprType::new("text/turtle").with_param("charset", "utf-8"),
            turtle.into_bytes(),
        )
        .cacheable())
    }

    fn name(&self) -> &str {
        "cms-graph"
    }

    fn describe(&self) -> Description {
        Description::new("urn:cms:graph:bookmarks")
            .summary(
                "Bookmarks as RDF/Turtle: the org bookmarks file read through the kernel \
                 and transrepted onto the dc:subject tag axis.",
            )
            .verb(Verb::Source)
            .output(TURTLE)
            .requires(FS_READ)
    }
}

/// The CONSTRUCT that normalizes Zotero's RDF onto the CMS axis: each `bib:Book` becomes
/// a skolemized `cms:Book` with `dc:title`, `dc:creator` ("Surname, Given" per author),
/// slugged `dc:subject` tags (letter-bearing only — drops call-number noise), and an
/// Open Library title-search as `dc:identifier` so a book renders like a bookmark card.
///
/// The Open Library search is the *fallback* link, all the export alone can offer. Where the Zotero
/// link overlay knows a `cms:readerUrl` for a book, the view prefers it and the card opens the
/// actual EPUB/PDF (see `READER_WHERE`). That join is deliberately NOT done here: this CONSTRUCT
/// parses a 4.4 MB RDF/XML export and is the one expensive step in the room, so it stays a pure
/// function of the export and stays CACHED. Joining a file the pass rewrites would make it
/// uncacheable by propagation and put a full re-parse on every page render.
const BOOK_CONSTRUCT: &str = r#"PREFIX bib: <http://purl.org/net/biblio#>
PREFIX dc: <http://purl.org/dc/elements/1.1/>
PREFIX z: <http://www.zotero.org/namespaces/export#>
PREFIX foaf: <http://xmlns.com/foaf/0.1/>
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX cms: <https://ikigai-rs.dev/ns/cms#>
CONSTRUCT { ?id a cms:Book ; dc:title ?title ; dc:identifier ?lookup ; dc:creator ?author ; dc:subject ?slug ; cms:isbn ?isbn ; dc:description ?description }
WHERE {
  ?book a bib:Book ; dc:title ?title .
  OPTIONAL { ?book dc:description ?description }
  BIND(IRI(CONCAT("urn:cms:book:", SHA256(STR(?book)))) AS ?id)
  BIND(CONCAT("https://openlibrary.org/search?q=", ENCODE_FOR_URI(?title)) AS ?lookup)
  # Zotero keys a book's subject IRI on its ISBN (urn:isbn:…) — surface it so the tag-suggest pass
  # can look the book up in OpenLibrary by ISBN. Unbound (no triple) when the book has no ISBN. The
  # OPTIONAL carries a triple anchor (not just BIND/FILTER) so Oxigraph binds ?isbn.
  OPTIONAL {
    ?book a bib:Book .
    FILTER(STRSTARTS(STR(?book), "urn:isbn:"))
    BIND(REPLACE(STR(?book), "^urn:isbn:", "") AS ?isbn)
  }
  OPTIONAL {
    ?book bib:authors ?seq . ?seq ?ap ?person .
    FILTER(STRSTARTS(STR(?ap), "http://www.w3.org/1999/02/22-rdf-syntax-ns#_"))
    ?person foaf:surname ?sn . OPTIONAL { ?person foaf:givenName ?gn }
    BIND(IF(BOUND(?gn), CONCAT(?sn, ", ", ?gn), ?sn) AS ?author)
  }
  OPTIONAL {
    ?book dc:subject ?tn . ?tn rdf:value ?tag .
    BIND(LCASE(REPLACE(REPLACE(?tag, "[^a-zA-Z0-9]+", "-"), "(^-+|-+$)", "")) AS ?slug0)
    FILTER(REGEX(?slug0, "[a-z]"))
    BIND(?slug0 AS ?slug)
  }
}"#;

/// `urn:cms:src:zotero` — the Zotero `My Library.rdf`, served as RDF/XML with an injected
/// `xml:base` so its relative IRIs (`#item_N`) resolve when SPARQL parses it. A dedicated
/// source (not a `FileEndpoint`) because the filename has a space and the file needs the
/// base-injection preprocessing.
///
/// Cacheable under its OWN IRI as the golden thread, the convention `ikigai-fs` follows for a
/// file it serves. Nothing cut it before: the read was `.cacheable()` with an empty thread
/// set, so the library — and `urn:cms:graph:books`, the expensive parse derived from it, which
/// inherits this thread — was served forever, with a re-export invisible until a restart.
/// Declaring the thread does not add a watcher; it makes the cut POSSIBLE
/// (`urn:kernel:cut urn:cms:src:zotero`, or a host watcher on the file), which an empty thread
/// set never was.
struct ZoteroSource(PathBuf);

#[async_trait]
impl Endpoint for ZoteroSource {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let text = std::fs::read_to_string(&self.0)
            .map_err(|e| Error::Endpoint(format!("read zotero library: {e}")))?;
        let based = text.replacen("<rdf:RDF", "<rdf:RDF xml:base=\"http://zotero.local/\"", 1);
        Ok(Representation::new(
            ReprType::new("application/rdf+xml").with_param("charset", "utf-8"),
            based.into_bytes(),
        )
        .cacheable()
        .depends_on(inv.request.target.as_str()))
    }

    fn name(&self) -> &str {
        "cms-src-zotero"
    }

    fn describe(&self) -> Description {
        Description::new("urn:cms:src:zotero")
            .summary("The Zotero RDF library (My Library.rdf), base-injected for parsing.")
            .verb(Verb::Source)
            // Zotero's own document, verbatim: its blank nodes (authors, tags) are the
            // export's, skolemized downstream by `urn:cms:graph:books`' CONSTRUCT.
            .output("application/rdf+xml")
            // A file read, gated like the jail's reads.
            .requires(FS_READ)
    }
}

/// `urn:cms:graph:books` — Zotero books normalized onto the CMS axis via [`BOOK_CONSTRUCT`].
/// Tolerant of no library configured (or a parse failure): yields empty Turtle so the
/// whole graph degrades to bookmarks-only rather than failing.
struct BooksGraph;

#[async_trait]
impl Endpoint for BooksGraph {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let construct = Iri::parse("urn:sparql:construct").expect("valid IRI");
        let req = Request::new(Verb::Source, construct)
            .with_arg("query", ArgRef::Inline(BOOK_CONSTRUCT.as_bytes().to_vec()))
            .with_arg("graph", ArgRef::Inline(b"urn:cms:src:zotero".to_vec()))
            .with_arg("as", ArgRef::Inline(b"turtle".to_vec()));
        match inv.issue(req).await {
            Ok(repr) => Ok(Representation::new(
                ReprType::new("text/turtle").with_param("charset", "utf-8"),
                repr.bytes,
            )
            .cacheable()),
            // A refusal is the caller's answer, never "no books" — an empty graph cached under
            // the caller's capability would say the library is empty.
            Err(e @ Error::Denied(_)) => Err(e),
            // No library, or one that does not parse (a re-export caught mid-write, a file briefly
            // absent): degrade to no books rather than fail the room. But the fallback is a
            // COMPOSITE's answer to a failed read, and a failed sub-request records no thread —
            // so an empty graph cached as it stood hung from nothing, and the documented cut on
            // `urn:cms:src:zotero` could never bring the books back short of a restart. It hangs
            // from the library's thread explicitly: the same cut that recomputes a good export
            // recovers a bad one.
            Err(e) => {
                eprintln!("urn:cms:graph:books: no books this read: {e}");
                Ok(Representation::new(
                    ReprType::new("text/turtle").with_param("charset", "utf-8"),
                    Vec::new(),
                )
                .cacheable()
                .depends_on("urn:cms:src:zotero"))
            }
        }
    }

    fn name(&self) -> &str {
        "cms-graph-books"
    }

    fn describe(&self) -> Description {
        Description::new("urn:cms:graph:books")
            .summary(
                "Zotero books normalized onto the CMS axis (cms:Book, dc:title/creator/subject).",
            )
            .verb(Verb::Source)
            .output(TURTLE)
            // Derived from the library file. Declared here too so the kernel's floor refuses
            // an ungranted caller BEFORE the `Err(_) => Vec::new()` above could turn that
            // refusal into an empty, cacheable graph.
            .requires(FS_READ)
    }
}

/// `urn:cms:graph` — the whole CMS: bookmarks ⊕ books, as one Turtle document (both are
/// Turtle; concatenation is valid and needs no extra dependency). Cacheable and
/// golden-threaded through the two sub-graphs it issues.
struct CmsGraph;

#[async_trait]
impl Endpoint for CmsGraph {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let bookmarks = inv
            .issue(Request::new(
                Verb::Source,
                Iri::parse("urn:cms:graph:bookmarks").expect("valid IRI"),
            ))
            .await?;
        // Type the bookmarks `cms:Bookmark` (ikigai-cms doesn't emit a type; books already
        // carry `cms:Book`). Constructed over the bookmarks graph alone, so it can't touch
        // books. This makes the type facet honest: every resource declares its kind.
        let bookmark_types = inv
            .issue(
                Request::new(
                    Verb::Source,
                    Iri::parse("urn:sparql:construct").expect("valid IRI"),
                )
                .with_arg(
                    "query",
                    ArgRef::Inline(
                        "PREFIX dc: <http://purl.org/dc/elements/1.1/> \
                         PREFIX cms: <https://ikigai-rs.dev/ns/cms#> \
                         CONSTRUCT { ?s a cms:Bookmark } WHERE { ?s dc:identifier ?u }"
                            .as_bytes()
                            .to_vec(),
                    ),
                )
                .with_arg("graph", ArgRef::Inline(b"urn:cms:graph:bookmarks".to_vec()))
                .with_arg("as", ArgRef::Inline(b"turtle".to_vec())),
            )
            .await?;
        let books = inv
            .issue(Request::new(
                Verb::Source,
                Iri::parse("urn:cms:graph:books").expect("valid IRI"),
            ))
            .await?;
        // Presentations already carry `a cms:Presentation` (typed at the source), so unlike
        // bookmarks they need no separate type-construct. Empty when no root is configured.
        let presentations = inv
            .issue(Request::new(
                Verb::Source,
                Iri::parse("urn:cms:graph:presentations").expect("valid IRI"),
            ))
            .await?;
        // The tag overlays: promoted tags (dc:subject) and provisional suggestions
        // (cms:suggestedTag), kept off the regenerated sources. Both are self-contained Turtle, so
        // they concatenate like the rest. Issued through the kernel so a promote/dismiss (which
        // rewrites the file) cuts this graph's thread and the room re-derives.
        let approved = inv
            .issue(Request::new(
                Verb::Source,
                Iri::parse("urn:cms:graph:tags-approved").expect("valid IRI"),
            ))
            .await?;
        let suggestions = inv
            .issue(Request::new(
                Verb::Source,
                Iri::parse("urn:cms:graph:suggestions").expect("valid IRI"),
            ))
            .await?;
        let dismissed = inv
            .issue(Request::new(
                Verb::Source,
                Iri::parse("urn:cms:graph:dismissed").expect("valid IRI"),
            ))
            .await?;
        // The Zotero link overlay: each matched book's durable `urn:zotero:item:{KEY}` identity and,
        // where the library holds a readable copy, the `cms:readerUrl` the views prefer over the
        // Open Library fallback. Merged HERE rather than inside the books graph on purpose — this
        // graph is already uncacheable, so a rewritten overlay is picked up on the next read,
        // while `urn:cms:graph:books` (the expensive 4.4 MB export parse) stays cached.
        let zotero_links = inv
            .issue(Request::new(
                Verb::Source,
                Iri::parse("urn:cms:graph:zotero-links").expect("valid IRI"),
            ))
            .await?;
        let mut turtle = bookmarks.bytes;
        turtle.push(b'\n');
        turtle.extend_from_slice(&bookmark_types.bytes);
        turtle.push(b'\n');
        turtle.extend_from_slice(&books.bytes);
        turtle.push(b'\n');
        turtle.extend_from_slice(&presentations.bytes);
        turtle.push(b'\n');
        turtle.extend_from_slice(&approved.bytes);
        turtle.push(b'\n');
        turtle.extend_from_slice(&suggestions.bytes);
        turtle.push(b'\n');
        turtle.extend_from_slice(&dismissed.bytes);
        turtle.push(b'\n');
        turtle.extend_from_slice(&zotero_links.bytes);
        Ok(Representation::new(
            ReprType::new("text/turtle").with_param("charset", "utf-8"),
            turtle,
        ))
    }

    fn name(&self) -> &str {
        "cms-graph"
    }

    fn describe(&self) -> Description {
        Description::new("urn:cms:graph")
            .summary(
                "The whole CMS graph as RDF/Turtle — bookmarks ⊕ Zotero books on one \
                 dc:subject/dc:title axis. Point `urn:sparql:* graph=urn:cms:graph` at it.",
            )
            .verb(Verb::Source)
            .output(TURTLE)
            .requires(FS_READ)
    }
}

/// `urn:cms:graph:tags-approved` — the approved-tag overlay (`<resource> dc:subject "tag"`), read
/// from the persisted store. Uncacheable: a promote rewrites the file outside the kernel's fs
/// thread, so it must be re-read (the whole graph is uncacheable for the same reason).
struct ApprovedGraph {
    tags: crate::tagstore::TagPaths,
}

#[async_trait]
impl Endpoint for ApprovedGraph {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        Ok(Representation::new(
            ReprType::new("text/turtle").with_param("charset", "utf-8"),
            self.tags.approved_turtle().into_bytes(),
        ))
    }
    fn name(&self) -> &str {
        "cms-graph-tags-approved"
    }
    fn describe(&self) -> Description {
        Description::new("urn:cms:graph:tags-approved")
            .summary("The human-approved tag overlay (dc:subject) merged into urn:cms:graph.")
            .verb(Verb::Source)
            .output(TURTLE)
            // A private file read with std::fs: nothing but this declaration gates it.
            .requires(FS_READ)
    }
}

/// `urn:cms:graph:zotero-links` — the Zotero link overlay: a durable `cms:zoteroItem` identity per
/// matched book and a `cms:readerUrl` for the ones whose library copy is readable, written by the
/// `urn:cms:zotero-links` pass. [`BOOK_CONSTRUCT`] joins it, so a book card's link points at the
/// actual EPUB/PDF instead of an Open Library search.
///
/// Absent file → empty Turtle, never an error. The books graph resolves this on every build, so an
/// error here would take the entire book half of the room down with it; a machine that has never
/// run the pass simply gets the Open Library fallback. Uncacheable (see [`ApprovedGraph`]).
struct ZoteroLinksGraph {
    tags: crate::tagstore::TagPaths,
}

#[async_trait]
impl Endpoint for ZoteroLinksGraph {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let turtle = std::fs::read(&self.tags.zotero_links).unwrap_or_default();
        Ok(Representation::new(
            ReprType::new("text/turtle").with_param("charset", "utf-8"),
            turtle,
        ))
    }
    fn name(&self) -> &str {
        "cms-graph-zotero-links"
    }
    fn describe(&self) -> Description {
        Description::new("urn:cms:graph:zotero-links")
            .summary(
                "The Zotero link overlay (cms:zoteroItem identity + cms:readerUrl) joined by the \
                 books graph.",
            )
            .verb(Verb::Source)
            .output(TURTLE)
            // A private file read with std::fs: nothing but this declaration gates it.
            .requires(FS_READ)
    }
}

/// `urn:cms:graph:suggestions` — the provisional-suggestion overlay (`<resource> cms:suggestedTag
/// "tag"`), read from the persisted store. Uncacheable (see [`ApprovedGraph`]).
struct SuggestionsGraph {
    tags: crate::tagstore::TagPaths,
}

#[async_trait]
impl Endpoint for SuggestionsGraph {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        Ok(Representation::new(
            ReprType::new("text/turtle").with_param("charset", "utf-8"),
            self.tags.suggestions_turtle().into_bytes(),
        ))
    }
    fn name(&self) -> &str {
        "cms-graph-suggestions"
    }
    fn describe(&self) -> Description {
        Description::new("urn:cms:graph:suggestions")
            .summary("The provisional tag-suggestion overlay (cms:suggestedTag) merged into urn:cms:graph.")
            .verb(Verb::Source)
            .output(TURTLE)
            // A private file read with std::fs: nothing but this declaration gates it.
            .requires(FS_READ)
    }
}

/// `urn:cms:graph:dismissed` — the dismissed-tag overlay (`<resource> cms:dismissedTag "tag"`),
/// read from the persisted store. Merged into `urn:cms:graph` so the tag-suggest pass can exclude a
/// dismissed book from its candidate set (not rendered). Uncacheable (see [`ApprovedGraph`]).
struct DismissedGraph {
    tags: crate::tagstore::TagPaths,
}

#[async_trait]
impl Endpoint for DismissedGraph {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        Ok(Representation::new(
            ReprType::new("text/turtle").with_param("charset", "utf-8"),
            self.tags.dismissed_turtle().into_bytes(),
        ))
    }
    fn name(&self) -> &str {
        "cms-graph-dismissed"
    }
    fn describe(&self) -> Description {
        Description::new("urn:cms:graph:dismissed")
            .summary("The dismissed-tag overlay (cms:dismissedTag) merged into urn:cms:graph.")
            .verb(Verb::Source)
            .output(TURTLE)
            // A private file read with std::fs: nothing but this declaration gates it.
            .requires(FS_READ)
    }
}

/// `urn:cms:tag-approve` (Sink) — promote a suggested tag to a real `dc:subject`, returning the
/// promoted tag as a normal chip so the `+` button swaps its pending chip for this in place (the
/// resource now carries a real tag, and the overlay write makes it browsable under that tag).
struct TagApprove {
    tags: crate::tagstore::TagPaths,
}

/// The resource a tag action acts on, held to its declared class (`rdfs:Resource`): an IRI.
/// The overlays are Turtle files written verbatim (`<{book}> …`), and the whole
/// `urn:cms:graph` union is parsed as one document — so a `book` that is not an IRI does not
/// fail one call, it poisons every view until someone edits the file by hand.
/// `ikigai-conformance` found exactly that: its ENFORCED probe ran the then-ungated Sink with
/// `book=x`, and every later face in the walk failed to parse.
fn book_arg(inv: &Invocation<'_>) -> Result<String> {
    let book = inv.inline_str("book")?;
    Iri::parse(book)
        .map(|_| book.to_string())
        .map_err(|e| Error::InvalidArgument {
            name: "book".to_string(),
            detail: format!("not an IRI: {e}"),
        })
}

/// The tag a tag action acts on: the named `tag`, else the piped value / sink body `content`
/// (`… | urn:cms:tag-approve book=…`) — the pipeline convention, both spellings declared.
/// Neither present is `MissingArgument("tag")`, the named spelling.
fn tag_arg<'a>(inv: &'a Invocation<'_>) -> Result<&'a str> {
    match inv.inline_str("tag") {
        Err(Error::MissingArgument(_)) => inv
            .inline_str("content")
            .map_err(|_| Error::MissingArgument("tag".to_string())),
        other => other,
    }
}

/// The inputs both tag actions share: the resource, and the tag in either spelling.
fn tag_action_inputs(description: Description) -> Description {
    description
        .input(
            ArgSpec::new("book")
                .summary("the resource IRI the tag is on")
                .class(RDFS_RESOURCE),
        )
        .input(
            ArgSpec::new("tag")
                .summary("the tag literal; falls back to piped `content` — one of the two must be present")
                .class(XSD_STRING)
                .optional(),
        )
        .input(
            ArgSpec::new("content")
                .summary("the tag literal as piped content — the `… | urn:cms:tag-*` form")
                .class(XSD_STRING)
                .optional(),
        )
        .output(HTML)
        // Rewrites an overlay file in the data home: a file write, gated as one.
        .requires(FS_WRITE)
}

#[async_trait]
impl Endpoint for TagApprove {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let book = book_arg(inv)?;
        let tag = tag_arg(inv)?.to_string();
        // A decision the overlay refused (unreadable, unwritable) is an error, never the promoted
        // chip: the reader would see a tag approved that was never written.
        if self.tags.try_approve(&book, &tag).is_none() {
            return Err(not_recorded("approved"));
        }
        // The segment is RFC 3986's unreserved set, the same output as SPARQL's `ENCODE_FOR_URI`,
        // which the stylesheets' chips are built from; the server's `/r/` route decodes it back.
        let (t, seg) = (html_text(&tag), url_segment(&tag));
        let html = format!(
            "<a class=\"cms-tag\" hx-target=\"#room\" href=\"/r/urn:cms:view:{seg}\" \
             hx-get=\"/r/urn:cms:view:{seg}\">#{t}</a>"
        );
        Ok(Representation::new(
            ReprType::new("text/html").with_param("charset", "utf-8"),
            html.into_bytes(),
        ))
    }
    fn name(&self) -> &str {
        "cms-tag-approve"
    }
    fn describe(&self) -> Description {
        tag_action_inputs(
            Description::new("urn:cms:tag-approve")
                .summary("Promote a suggested tag to an approved dc:subject tag (Sink executes).")
                .verb(Verb::Sink),
        )
    }
}

/// The refusal a tag action answers when its overlay could not record the decision. The overlay
/// and the cause are in the server log ([`crate::tagstore`]'s `update`); the reader is told only
/// that nothing changed, so the suggestion stays and can be tried again.
fn not_recorded(decision: &str) -> Error {
    Error::Endpoint(format!(
        "the tag overlay could not be written, so the tag was not {decision}; nothing changed"
    ))
}

/// `urn:cms:tag-reject` (Sink) — dismiss a suggestion, returning nothing so the `x` button removes
/// its pending chip.
struct TagReject {
    tags: crate::tagstore::TagPaths,
}

#[async_trait]
impl Endpoint for TagReject {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let book = book_arg(inv)?;
        let tag = tag_arg(inv)?.to_string();
        if self.tags.try_reject(&book, &tag).is_none() {
            return Err(not_recorded("dismissed"));
        }
        Ok(Representation::new(
            ReprType::new("text/html").with_param("charset", "utf-8"),
            Vec::new(),
        ))
    }
    fn name(&self) -> &str {
        "cms-tag-reject"
    }
    fn describe(&self) -> Description {
        tag_action_inputs(
            Description::new("urn:cms:tag-reject")
                .summary("Dismiss a tag suggestion (Sink executes).")
                .verb(Verb::Sink),
        )
    }
}

/// Percent-decode an IRI segment (`%XX` → the byte; a `%` not followed by two hex digits is kept
/// as is). NOT form decoding: `+` is a literal `+` in an IRI, which is how a `c++` tag survives.
/// Invalid UTF-8 after decoding is replaced, never a panic.
pub fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(hi), Some(lo)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Escape a value riding into a SPARQL double-quoted string literal (`STRING_LITERAL2`), which
/// forbids `"`, `\`, LF and CR raw — a search for text pasted with a line break was a query
/// syntax error.
fn sparql_lit(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// The `cms:` class for a content-type slug (`book` | `bookmark` | `presentation`), or
/// `None` for an unknown kind. **The single source of truth for the type↔class map** — both
/// the type view and a tag view's `type` scope resolve through it, so they can't disagree.
/// (They did: a missing `presentation` arm made a scoped tag view silently drop its filter
/// while the header still said "Presentations".)
///
/// ADDING A CONTENT TYPE means updating, in lockstep:
/// 1. this map, plus a graph source that types the resource `a cms:{Class}`;
/// 2. `type_label` below (the plural header a type view shows);
/// 3. a **colour rule** `.cms-card[data-kind="{slug}"]` (+ dark variant) in `dist/index.html`.
///    The card *rendering* is generic — every card carries a `cms:kind` slug (see
///    `KIND_CONSTRUCT`) that the stylesheets turn into `data-kind`, so only the colour is
///    per-type; a new type with no rule just shows no accent until you add one.
fn cms_class(ty: &str) -> Option<&'static str> {
    match ty {
        "book" => Some("Book"),
        "bookmark" => Some("Bookmark"),
        "presentation" => Some("Presentation"),
        _ => None,
    }
}

/// The human display label for a content-type slug — the plural, capitalized header a type view
/// (or a tag's type scope) shows: `book` → `Books`. Kept beside `cms_class`, in lockstep, so the
/// header can't drift from the filter. Unknown slugs never reach here — the type view rejects
/// them before a facet is built — so the fallback is only a total-match formality.
fn type_label(ty: &str) -> &'static str {
    match ty {
        "book" => "Books",
        "bookmark" => "Bookmarks",
        "presentation" => "Presentations",
        _ => "Items",
    }
}

/// Emit each card's kind as a lowercased slug (`cms:kind "presentation"`) so the stylesheets
/// can tag it `data-kind` for per-type colouring — with no per-type logic in the SPARQL or
/// the XSLT (the slug is derived from whatever `cms:` type the resource carries). Appended to
/// the card views' CONSTRUCT/WHERE. Requires `PREFIX cms:` on the query.
const KIND_CONSTRUCT: &str = " ; cms:kind ?kind";
const KIND_WHERE: &str = " OPTIONAL { ?s a ?kt . \
    FILTER(STRSTARTS(STR(?kt), \"https://ikigai-rs.dev/ns/cms#\")) \
    BIND(LCASE(REPLACE(STR(?kt), \"^.*#\", \"\")) AS ?kind) }";

/// Carry provisional tag suggestions onto every card, joined from the `urn:cms:graph:suggestions`
/// overlay (merged into `urn:cms:graph`). Multi-valued like `dc:subject` — repeated RDF/XML
/// elements the stylesheet renders as pending chips with `+`/`x`.
const SUGGEST_CONSTRUCT: &str = " ; cms:suggestedTag ?sg";
const SUGGEST_WHERE: &str = " OPTIONAL { ?s cms:suggestedTag ?sg }";

/// Each card's tags as `cms:tagChip` literals, `"{the tag, percent-encoded} {the tag}"`: the
/// stylesheets build a chip's `/r/urn:cms:view:…` link from the part before the first space and its
/// label from the rest. ENCODE_FOR_URI writes a space as `%20`, so the first space always splits
/// them, and one literal keeps the encoded form paired with its own label (two multi-valued
/// properties would not). Encoded by the query because the XSLT engine has no URI encoder; a `?`,
/// `#` or `/` left raw in a chip's path ended it, and the chip opened another view (ledger #1794).
/// Requires the WHERE to bind `?tag` (each view joins `dc:subject ?tag`).
const TAG_CHIP_CONSTRUCT: &str = " ; cms:tagChip ?chip";
const TAG_CHIP_BIND: &str = " BIND(CONCAT(ENCODE_FOR_URI(?tag), \" \", ?tag) AS ?chip)";

/// Prefer the readable copy. A book's own `dc:identifier` is an Open Library search — all the
/// Zotero export can offer — but the `urn:cms:graph:zotero-links` overlay knows the web-reader URL
/// for the books whose EPUB/PDF is in Zotero storage. Every card therefore renders
/// `COALESCE(reader, own identifier)`: a book with a readable copy opens the book, everything else
/// is untouched.
///
/// Done at the view rather than in `BOOK_CONSTRUCT` so the expensive export parse stays cacheable —
/// the overlay changes when the pass runs, the export only when Zotero is re-exported.
const READER_CONSTRUCT: &str = "?s dc:title ?t ; dc:identifier ?link";
const READER_WHERE: &str = " OPTIONAL { ?s cms:readerUrl ?reader } \
    BIND(COALESCE(?reader, ?u) AS ?link)";

/// The validated card stylesheet from the `style` arg — only shipped card themes are
/// honored (never resolve an arbitrary `urn:cms:style:*` off a client string).
fn card_style<'a>(inv: &'a Invocation<'_>) -> &'a str {
    match inv.inline_str("style").unwrap_or("catalog") {
        s @ ("catalog" | "mosaic" | "agenda") => s,
        _ => "catalog",
    }
}

/// Run a SPARQL query through the kernel (`as` format) and pipe the result through a
/// stylesheet resource (`urn:cms:style:{style}`) via `urn:xslt:transform` — the shared
/// spine of every view: **a view is a query, rendered by a stylesheet resource.** The
/// result is cacheable and golden-threaded through the queries it issues, so an edit to
/// the graph refreshes it.
async fn render(
    inv: &Invocation<'_>,
    sparql: &str,
    query: String,
    as_fmt: &str,
    style: &str,
) -> Result<Representation> {
    let q = Iri::parse(sparql).expect("valid sparql IRI");
    let out = inv
        .issue(
            Request::new(Verb::Source, q)
                .with_arg("query", ArgRef::Inline(query.into_bytes()))
                .with_arg("graph", ArgRef::Inline(b"urn:cms:graph".to_vec()))
                .with_arg("as", ArgRef::Inline(as_fmt.as_bytes().to_vec())),
        )
        .await?;
    let xslt = Iri::parse("urn:xslt:transform").expect("valid IRI");
    let html = inv
        .issue(
            Request::new(Verb::Source, xslt)
                .with_arg("content", ArgRef::Inline(out.bytes))
                .with_arg(
                    "stylesheet",
                    ArgRef::Inline(format!("urn:cms:style:{style}").into_bytes()),
                ),
        )
        .await?;
    Ok(Representation::new(
        ReprType::new("text/html").with_param("charset", "utf-8"),
        html.bytes,
    )
    .cacheable())
}

/// How many resources a card view shows per page. A big tag (`#webassembly` has 200+)
/// or a broad type would otherwise render every card in one fragment.
const PAGE_SIZE: usize = 60;

/// The page start from the `offset` arg (0 = first page). Anything unparseable → 0, so a
/// missing/garbage offset just shows page one rather than erroring.
fn page_offset(inv: &Invocation<'_>) -> usize {
    inv.inline_str("offset")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// The `ORDER BY` term for the sort variable from the `dir` arg: `DESC(?v)` for
/// `dir=desc`, else plain `?v` (ascending — the default and every other value). The var is
/// caller-supplied (never client input), so this only ever wraps a fixed variable.
fn order_by(inv: &Invocation<'_>, var: &str) -> String {
    match inv.inline_str("dir") {
        Ok("desc") => format!("DESC({var})"),
        _ => var.to_string(),
    }
}

/// The sort direction arg normalized to `"desc"` or `"asc"` (default) — for the view hx-vals.
fn dir_arg(inv: &Invocation<'_>) -> &'static str {
    if inv.inline_str("dir") == Ok("desc") {
        "desc"
    } else {
        "asc"
    }
}

/// The CONSTRUCT template fragment that carries a card view's ORDER onto every card:
/// `cms:sortKey` is the value the page query ordered by (`var`), `cms:sortDir` the direction
/// (`dir_arg`'s `"asc"`/`"desc"`, never client text). The card stylesheets sort on them.
///
/// The page's `ORDER BY` chooses WHICH resources are on the page; it cannot fix the order the
/// cards render in, because a CONSTRUCT answers a GRAPH, and a graph has no order. The rows
/// used to come out in solution order, which the stylesheets relied on, until ikigai-sparql
/// 0.2.6 started writing every CONSTRUCT answer in one canonical order so its cacheable bytes
/// are stable (ledger #1566): then `dir=desc` rendered in the same order as `asc`. So the
/// order the reader sees is stated as data and applied where the cards are laid out.
fn sort_construct(inv: &Invocation<'_>, var: &str) -> String {
    format!(" ; cms:sortKey {var} ; cms:sortDir \"{}\"", dir_arg(inv))
}

/// A paginated resource subquery `{ SELECT {vars} … }` yielding the page
/// `[offset, offset+PAGE_SIZE)` of DISTINCT resources matching `body`, ordered by `order`.
///
/// It nests two slices — **OFFSET in the inner query (no LIMIT), LIMIT in the outer (no
/// OFFSET)** — rather than a single `LIMIT n OFFSET m`. Semantically identical, but it dodges
/// an oxigraph bug: sparopt 0.3.6's cardinality estimator computes `length - start` for a
/// `LIMIT/OFFSET` slice and PANICS (`attempt to subtract with overflow`) whenever `m > n` —
/// i.e. any page past the first at a small page size. Split, each slice has only a start OR
/// a length, so the subtraction never runs.
fn paged_subquery(vars: &str, body: &str, order: &str, offset: usize) -> String {
    format!(
        "{{ SELECT {vars} WHERE {{ \
             {{ SELECT DISTINCT {vars} WHERE {{ {body} }} ORDER BY {order} OFFSET {offset} }} \
         }} ORDER BY {order} LIMIT {PAGE_SIZE} }}"
    )
}

/// Count the resources a view's pattern matches (its `SELECT (COUNT(DISTINCT ?s) AS ?n)`),
/// so the pager knows the total and whether a next page exists. Golden-threaded like the
/// page query, so a graph edit refreshes it.
async fn count_resources(inv: &Invocation<'_>, query: String) -> Result<usize> {
    let sel = Iri::parse("urn:sparql:select").expect("valid sparql IRI");
    let out = inv
        .issue(
            Request::new(Verb::Source, sel)
                .with_arg("query", ArgRef::Inline(query.into_bytes()))
                .with_arg("graph", ArgRef::Inline(b"urn:cms:graph".to_vec())),
        )
        .await?;
    let json: serde_json::Value =
        serde_json::from_slice(&out.bytes).unwrap_or(serde_json::Value::Null);
    Ok(json["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0))
}

/// The first/prev/next/last pager appended under a page of cards. Each live control is an
/// htmx `hx-get` to `/r/{iri}?offset={target}` (the other args — style/dir/type/q — ride the
/// enclosing view's inherited `hx-vals`, so paging preserves them); an edge that doesn't exist
/// renders as a dimmed span. Empty when it all fits on one page.
fn pager_html(iri: &str, offset: usize, total: usize) -> String {
    if total <= PAGE_SIZE {
        return String::new();
    }
    let start = offset + 1;
    let end = (offset + PAGE_SIZE).min(total);
    let last = (total - 1) / PAGE_SIZE * PAGE_SIZE; // offset of the final page
    let at_start = offset == 0;
    let at_end = end >= total;
    // One pager control: a live htmx button that jumps to `target`, or a dimmed span at an edge.
    let ctl = |avail: bool, target: usize, label: &str| {
        if avail {
            format!(
                "<button class=\"cms-page\" hx-get=\"/r/{iri}?offset={target}\">{label}</button>"
            )
        } else {
            format!("<span class=\"cms-page cms-page-off\">{label}</span>")
        }
    };
    let mut nav = String::from("<nav class=\"cms-pager\" aria-label=\"pages\">");
    nav.push_str(&ctl(!at_start, 0, "« first"));
    nav.push_str(&ctl(!at_start, offset.saturating_sub(PAGE_SIZE), "‹ prev"));
    nav.push_str(&format!(
        "<span class=\"cms-page-info\">{start}–{end} of {total}</span>"
    ));
    nav.push_str(&ctl(!at_end, offset + PAGE_SIZE, "next ›"));
    nav.push_str(&ctl(!at_end, last, "last »"));
    nav.push_str("</nav>");
    nav
}

/// The identity + args of the view being rendered — its public IRI (for the pager/controls)
/// and the current `style`/`dir`/`type`/`q`. Emitted as an inheritable `hx-vals` on the view
/// wrapper, so every htmx control inside (tag chips, pager) carries the same context without
/// baking it into each link.
struct ViewCtx<'a> {
    iri: &'a str,
    style: &'a str,
    dir: &'a str,
    type_scope: Option<&'a str>,
    q: Option<&'a str>,
    facet: Facet<'a>,
}

/// What the current view is faceted on — drives the context header's label and the target its
/// "clear" control returns to (a tag/search clears to the tag index; a type clears to the type
/// index). Kept as data so the header markup stays free of per-view branching.
enum Facet<'a> {
    Tag(&'a str),
    Search(&'a str),
    Type(&'a str),
}

/// The view context as an HTML-attribute-escaped JSON object for `hx-vals` (FND-H's `json_attr`,
/// ledger #1813), in the order style, dir, type, q.
fn view_hxvals(ctx: &ViewCtx<'_>) -> String {
    let mut pairs = vec![("style", ctx.style), ("dir", ctx.dir)];
    if let Some(t) = ctx.type_scope {
        pairs.push(("type", t));
    }
    if let Some(q) = ctx.q {
        pairs.push(("q", q));
    }
    json_attr(pairs)
}

/// The context header: what the view is faceted on, plus a `×` control that clears back to the
/// relevant index. Server-rendered so it always reflects the live view; the clear button is a
/// plain htmx `hx-get` (its target inherited from `#room`). A tag opened within a type carries
/// its scope as a trailing note. Markup-only — no computed state — so it lifts straight into an
/// external template later.
fn facet_html(ctx: &ViewCtx<'_>) -> String {
    let (label, clear_iri) = match ctx.facet {
        // A tag view's binding is the IRI's text, so a tag an IRI cannot carry raw is still
        // percent-encoded here; the header names the tag itself.
        Facet::Tag(t) => (format!("#{}", html_text(&pct_decode(t))), "urn:cms:tags"),
        Facet::Search(q) => (format!("&ldquo;{}&rdquo;", html_text(q)), "urn:cms:tags"),
        Facet::Type(t) => (type_label(t).to_string(), "urn:cms:types"),
    };
    // Fixed text, not the facet: it goes into two attributes and needs no escaping.
    let clear_name = match ctx.facet {
        Facet::Type(_) => "clear, back to the type index",
        Facet::Tag(_) | Facet::Search(_) => "clear, back to the tag index",
    };
    let scope = match ctx.type_scope {
        Some(s) if !s.is_empty() => {
            format!(
                "<span class=\"cms-facet-scope\">in {}</span>",
                type_label(s)
            )
        }
        _ => String::new(),
    };
    format!(
        "<div class=\"cms-facet\"><h2 class=\"cms-facet-label\">{label}</h2>{scope}\
         <button class=\"cms-facet-clear\" hx-get=\"/r/{clear_iri}\" title=\"{clear_name}\" \
         aria-label=\"{clear_name}\">&times;</button></div>"
    )
}

/// The restyle + sort toolbar. Each control overrides exactly ONE axis (style or dir) via its
/// own `hx-vals` and inherits the rest from the enclosing `.cms-view` wrapper — so restyling
/// keeps the tag/query and resorting keeps the style, with no context baked into the link.
/// Overriding only style/dir (never offset) means both actions land back on page one. Each group
/// is a set of toggle buttons: the current selection is `aria-pressed="true"` and does nothing,
/// so its state is announced, not only drawn. Markup-only.
fn toolbar_html(ctx: &ViewCtx<'_>) -> String {
    let iri = ctx.iri;
    let seg = |current: bool, overrides: &str, label: &str| -> String {
        if current {
            format!(
                "<button class=\"cms-seg-btn is-active\" type=\"button\" aria-pressed=\"true\">{label}</button>"
            )
        } else {
            format!(
                "<button class=\"cms-seg-btn\" type=\"button\" aria-pressed=\"false\" hx-get=\"/r/{iri}\" hx-vals='{overrides}'>{label}</button>"
            )
        }
    };
    let mut t = String::from(
        "<div class=\"cms-toolbar\"><div class=\"cms-seg\" role=\"group\" aria-label=\"style\">",
    );
    t.push_str(&seg(
        ctx.style == "catalog",
        "{\"style\":\"catalog\"}",
        "Catalog",
    ));
    t.push_str(&seg(
        ctx.style == "mosaic",
        "{\"style\":\"mosaic\"}",
        "Mosaic",
    ));
    t.push_str(&seg(
        ctx.style == "agenda",
        "{\"style\":\"agenda\"}",
        "Agenda",
    ));
    t.push_str("</div><div class=\"cms-seg\" role=\"group\" aria-label=\"sort\">");
    t.push_str(&seg(ctx.dir == "asc", "{\"dir\":\"asc\"}", "A\u{2192}Z"));
    t.push_str(&seg(ctx.dir == "desc", "{\"dir\":\"desc\"}", "Z\u{2192}A"));
    t.push_str("</div></div>");
    t
}

/// Render one page of a card view: a wrapper carrying the view context as `hx-vals`, the
/// page's CONSTRUCT through the stylesheet, then an htmx pager sized from `count_query`.
/// Shared by the tag, search, and type views — the pagination is uniform, the query differs.
async fn render_page(
    inv: &Invocation<'_>,
    ctx: &ViewCtx<'_>,
    count_query: String,
    construct_query: String,
    offset: usize,
) -> Result<Representation> {
    let total = count_resources(inv, count_query).await?;
    let cards = render(
        inv,
        "urn:sparql:construct",
        construct_query,
        "rdfxml",
        ctx.style,
    )
    .await?;
    // The wrapper's hx-vals is inherited by every control the fragment swaps into #room, so a
    // tag click or a page step keeps the current style/dir/type/q.
    let mut html =
        format!("<div class=\"cms-view\" hx-vals=\"{}\">", view_hxvals(ctx)).into_bytes();
    html.extend_from_slice(facet_html(ctx).as_bytes());
    html.extend_from_slice(toolbar_html(ctx).as_bytes());
    html.extend_from_slice(&cards.bytes);
    html.extend_from_slice(pager_html(ctx.iri, offset, total).as_bytes());
    html.extend_from_slice(b"</div>");
    Ok(Representation::new(
        ReprType::new("text/html").with_param("charset", "utf-8"),
        html,
    )
    .cacheable())
}

/// `urn:cms:view:{tag}` — the reading room for a tag: cards for every resource carrying
/// `dc:subject "{tag}"`, rendered through the chosen card stylesheet. Each card's tags ride as
/// repeated `cms:tagChip` elements (see [`TAG_CHIP_CONSTRUCT`]).
struct TagView;

#[async_trait]
impl Endpoint for TagView {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let tag = inv
            .bindings
            .get("tag")
            .ok_or_else(|| Error::MissingArgument("tag".to_string()))?;
        // The binding is the IRI's own text, so a tag an IRI cannot carry raw arrives
        // percent-encoded (`machine%20learning`); the graph holds the tag itself.
        let safe = sparql_lit(&pct_decode(tag));
        // Optional `type` scope: a tag click inside a type view stays within that kind.
        // Resolved through `cms_class` (the shared map), so the filter can never disagree
        // with the header the browser shows. An unknown/absent type → no filter (all kinds).
        let type_filter = match inv.inline_str("type").ok().and_then(cms_class) {
            Some(class) => format!("?s a <https://ikigai-rs.dev/ns/cms#{class}> . "),
            None => String::new(),
        };
        let offset = page_offset(inv);
        let order = order_by(inv, "?st");
        let sort = sort_construct(inv, "?st");
        let count_query = format!(
            "PREFIX dc: <http://purl.org/dc/elements/1.1/> \
             SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE {{ {type_filter}?s dc:subject \"{safe}\" }}"
        );
        // Page the *resources* (title-ordered, stable) in a subquery, then join each one's
        // full data — LIMIT/OFFSET on triples would slice a card in half.
        let paged = paged_subquery(
            "?s ?st",
            &format!("{type_filter}?s dc:subject \"{safe}\" ; dc:title ?st"),
            &order,
            offset,
        );
        let query = format!(
            "PREFIX dc: <http://purl.org/dc/elements/1.1/> \
             PREFIX cms: <https://ikigai-rs.dev/ns/cms#> \
             CONSTRUCT {{ {READER_CONSTRUCT}{TAG_CHIP_CONSTRUCT} ; dc:creator ?c{KIND_CONSTRUCT}{SUGGEST_CONSTRUCT}{sort} }} \
             WHERE {{ {paged} \
                      ?s dc:title ?t ; dc:identifier ?u ; dc:subject ?tag .{TAG_CHIP_BIND} OPTIONAL {{ ?s dc:creator ?c }}{KIND_WHERE}{SUGGEST_WHERE}{READER_WHERE} }}"
        );
        // The view's own controls (pager, toolbar) link back to it, so its tag goes into their
        // `/r/` paths encoded, as the chips' does.
        let view_iri = format!("urn:cms:view:{}", url_segment(&pct_decode(tag)));
        let ctx = ViewCtx {
            iri: &view_iri,
            style: card_style(inv),
            dir: dir_arg(inv),
            type_scope: inv.inline_str("type").ok(),
            q: None,
            facet: Facet::Tag(tag),
        };
        render_page(inv, &ctx, count_query, query, offset).await
    }

    fn name(&self) -> &str {
        "cms-view"
    }

    fn describe(&self) -> Description {
        card_view_inputs(
            Description::new("urn:cms:view")
                .summary(
                    "The reading room for a tag: an htmx HTML fragment of every resource \
                     carrying `dc:subject {tag}`, rendered as cards through a stylesheet \
                     resource. Optional `type` arg (book|bookmark|presentation) scopes the \
                     tag to a kind. A view is a query.",
                )
                .verb(Verb::Source)
                .input(
                    ArgSpec::new("tag")
                        .binding()
                        .summary("the tag (the `{tag}` of `urn:cms:view:{tag}`)")
                        .class(XSD_STRING),
                )
                .input(
                    ArgSpec::new("type")
                        .summary("scope the tag to one kind; absent = every kind")
                        .class(XSD_STRING)
                        .one_of(KINDS)
                        .optional(),
                ),
        )
    }
}

/// `urn:cms:search` — cards for resources whose `dc:title` contains the `q` term
/// (case-insensitive), capped so a common term can't return the whole graph. Renders
/// through the same card stylesheets as a tag view.
struct SearchView;

#[async_trait]
impl Endpoint for SearchView {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let q = inv.inline_str("q").unwrap_or("").trim();
        if q.is_empty() {
            return Err(Error::MissingArgument("q".to_string()));
        }
        let safe = sparql_lit(q);
        let offset = page_offset(inv);
        let order = order_by(inv, "?t");
        let sort = sort_construct(inv, "?t");
        // Match on title-contains; page the resources in a subquery so LIMIT/OFFSET slice
        // *resources*, then join each one's tags for its chips.
        let count_query = format!(
            "PREFIX dc: <http://purl.org/dc/elements/1.1/> \
             SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE {{ \
                 ?s dc:title ?t . FILTER(CONTAINS(LCASE(?t), LCASE(\"{safe}\"))) }}"
        );
        let paged = paged_subquery(
            "?s ?t ?u",
            &format!("?s dc:title ?t ; dc:identifier ?u . FILTER(CONTAINS(LCASE(?t), LCASE(\"{safe}\")))"),
            &order,
            offset,
        );
        let query = format!(
            "PREFIX dc: <http://purl.org/dc/elements/1.1/> \
             PREFIX cms: <https://ikigai-rs.dev/ns/cms#> \
             CONSTRUCT {{ {READER_CONSTRUCT}{TAG_CHIP_CONSTRUCT} ; dc:creator ?c{KIND_CONSTRUCT}{SUGGEST_CONSTRUCT}{sort} }} \
             WHERE {{ {paged} \
             OPTIONAL {{ ?s dc:subject ?tag{TAG_CHIP_BIND} }} OPTIONAL {{ ?s dc:creator ?c }}{KIND_WHERE}{SUGGEST_WHERE}{READER_WHERE} }}"
        );
        let ctx = ViewCtx {
            iri: "urn:cms:search",
            style: card_style(inv),
            dir: dir_arg(inv),
            type_scope: None,
            q: Some(q),
            facet: Facet::Search(q),
        };
        render_page(inv, &ctx, count_query, query, offset).await
    }

    fn name(&self) -> &str {
        "cms-search"
    }

    fn describe(&self) -> Description {
        card_view_inputs(
            Description::new("urn:cms:search")
                .summary(
                    "Search the room: cards for resources whose dc:title contains the `q` \
                     term (case-insensitive), paged. A view is a query.",
                )
                .verb(Verb::Source)
                .input(
                    ArgSpec::new("q")
                        .summary("the title search term")
                        .class(XSD_STRING),
                ),
        )
    }
}

/// `urn:cms:tags` — the tag index: the room's top tags by frequency, each a clickable
/// chip that opens its view. Renders SPARQL-results XML (a SELECT with counts) through
/// the `tags` stylesheet, so navigation itself is a query.
struct TagsIndex;

#[async_trait]
impl Endpoint for TagsIndex {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let query = "PREFIX dc: <http://purl.org/dc/elements/1.1/> \
             SELECT ?tag (ENCODE_FOR_URI(?tag) AS ?enc) (COUNT(DISTINCT ?s) AS ?n) \
             WHERE { ?s dc:subject ?tag } \
             GROUP BY ?tag ORDER BY DESC(?n) LIMIT 200"
            .to_string();
        render(inv, "urn:sparql:select", query, "xml", "tags").await
    }

    fn name(&self) -> &str {
        "cms-tags"
    }

    fn describe(&self) -> Description {
        Description::new("urn:cms:tags")
            .summary(
                "The tag index: the room's top tags by frequency, each a clickable chip \
                 that opens its view. A view is a query.",
            )
            .verb(Verb::Source)
            .output(HTML)
            .requires(FS_READ)
    }
}

/// `urn:cms:type:{type}` — cards for resources of a kind (`book` | `bookmark`), capped at
/// a browse sample; narrow further by tag or search. Renders through the card stylesheets.
struct TypeView;

#[async_trait]
impl Endpoint for TypeView {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        let ty = inv
            .bindings
            .get("type")
            .map(|s| s.to_string())
            .ok_or_else(|| Error::MissingArgument("type".to_string()))?;
        // Only the known kinds (never build an arbitrary `cms:{X}` class off a client string).
        let class = cms_class(&ty).ok_or_else(|| Error::Endpoint(format!("no type `{ty}`")))?;
        let offset = page_offset(inv);
        let order = order_by(inv, "?t");
        let sort = sort_construct(inv, "?t");
        let count_query = format!(
            "PREFIX cms: <https://ikigai-rs.dev/ns/cms#> \
             SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE {{ ?s a cms:{class} }}"
        );
        let paged = paged_subquery(
            "?s ?t ?u",
            &format!("?s a cms:{class} ; dc:title ?t ; dc:identifier ?u ."),
            &order,
            offset,
        );
        let query = format!(
            "PREFIX dc: <http://purl.org/dc/elements/1.1/> \
             PREFIX cms: <https://ikigai-rs.dev/ns/cms#> \
             CONSTRUCT {{ {READER_CONSTRUCT}{TAG_CHIP_CONSTRUCT} ; dc:creator ?c{KIND_CONSTRUCT}{SUGGEST_CONSTRUCT}{sort} }} \
             WHERE {{ {paged} \
             OPTIONAL {{ ?s dc:subject ?tag{TAG_CHIP_BIND} }} OPTIONAL {{ ?s dc:creator ?c }}{KIND_WHERE}{SUGGEST_WHERE}{READER_WHERE} }}"
        );
        let view_iri = format!("urn:cms:type:{ty}");
        let ctx = ViewCtx {
            iri: &view_iri,
            style: card_style(inv),
            dir: dir_arg(inv),
            type_scope: None,
            q: None,
            facet: Facet::Type(&ty),
        };
        render_page(inv, &ctx, count_query, query, offset).await
    }

    fn name(&self) -> &str {
        "cms-type"
    }

    fn describe(&self) -> Description {
        card_view_inputs(
            Description::new("urn:cms:type")
                .summary(
                    "Cards for resources of a kind (book | bookmark | presentation), paged. \
                     Narrow further by tag or search. A view is a query.",
                )
                .verb(Verb::Source)
                .input(
                    ArgSpec::new("type")
                        .binding()
                        .summary("the kind (the `{type}` of `urn:cms:type:{type}`)")
                        .class(XSD_STRING)
                        .one_of(KINDS),
                ),
        )
    }
}

/// `urn:cms:types` — the type index: each kind (`book`, `bookmark`) with a count, a
/// clickable chip opening its type view. Like the tag index, navigation is a query.
struct TypesIndex;

#[async_trait]
impl Endpoint for TypesIndex {
    async fn invoke(&self, inv: &Invocation<'_>) -> Result<Representation> {
        serves(inv, &self.describe())?;
        // CMS content kinds only (cms:Book, cms:Bookmark) — a source's schema triples can
        // leave stray rdf:Property/rdfs:Class/owl:Ontology types in the graph.
        let query = "PREFIX cms: <https://ikigai-rs.dev/ns/cms#> \
             SELECT ?label (COUNT(?s) AS ?n) WHERE { \
               ?s a ?type . \
               FILTER(STRSTARTS(STR(?type), \"https://ikigai-rs.dev/ns/cms#\")) \
               BIND(LCASE(REPLACE(STR(?type), \"^.*#\", \"\")) AS ?label) \
             } GROUP BY ?label ORDER BY DESC(?n)"
            .to_string();
        render(inv, "urn:sparql:select", query, "xml", "types").await
    }

    fn name(&self) -> &str {
        "cms-types"
    }

    fn describe(&self) -> Description {
        Description::new("urn:cms:types")
            .summary(
                "The type index: each kind (book, bookmark, presentation) with a count, a \
                 clickable chip that opens its type view. A view is a query.",
            )
            .verb(Verb::Source)
            .output(HTML)
            .requires(FS_READ)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ikigai_resolve::Resolver;

    /// A minimal Zotero RDF library: one book with an author and a tag, in the exact
    /// shape the real export uses (relative `#item` IRI, Seq of foaf:Person, AutomaticTag).
    const ZOTERO_FIXTURE: &str = r##"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
  xmlns:bib="http://purl.org/net/biblio#"
  xmlns:dc="http://purl.org/dc/elements/1.1/"
  xmlns:z="http://www.zotero.org/namespaces/export#"
  xmlns:foaf="http://xmlns.com/foaf/0.1/">
  <bib:Book rdf:about="#item_1">
    <z:itemType>book</z:itemType>
    <dc:title>Rust in Action</dc:title>
    <bib:authors><rdf:Seq><rdf:li><foaf:Person>
      <foaf:surname>McNamara</foaf:surname><foaf:givenName>Tim</foaf:givenName>
    </foaf:Person></rdf:li></rdf:Seq></bib:authors>
    <dc:subject><z:AutomaticTag><rdf:value>Rust</rdf:value></z:AutomaticTag></dc:subject>
  </bib:Book>
</rdf:RDF>"##;

    /// Write a tiny bookmarks fixture (and optionally a Zotero library) at the exact paths
    /// the kernel expects, then prove the full spine: fs read → transrept →
    /// `urn:cms:graph` → SPARQL.
    fn fixture_kernel(with_books: bool) -> (tempfile::TempDir, Kernel) {
        let dir = tempfile::tempdir().unwrap();
        let bm = dir.path().join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(
            &bm,
            "* Bookmarks\n\
             ** [[https://webassembly.org][WebAssembly]]\n\
             \x20  :PROPERTIES:\n\
             \x20  :TAGS: wasm web\n\
             \x20  :END:\n\
             ** [[https://quicwg.org][QUIC Working Group]]\n\
             \x20  :PROPERTIES:\n\
             \x20  :TAGS: quic networking\n\
             \x20  :END:\n",
        )
        .unwrap();
        let zotero = with_books.then(|| {
            let z = dir.path().join("zotero.rdf");
            std::fs::write(&z, ZOTERO_FIXTURE).unwrap();
            z
        });
        // Tag overlays in the same tempdir — hermetic, never the developer's real ~/.ikigai.
        let kernel = build_cms_kernel_with(
            dir.path().to_path_buf(),
            zotero,
            None,
            None,
            crate::tagstore::TagPaths::in_dir(dir.path()),
            None,
        );
        (dir, kernel)
    }

    fn kernel_over_fixture() -> (tempfile::TempDir, Kernel) {
        fixture_kernel(false)
    }

    fn select(kernel: &Kernel, query: &str) -> String {
        let request = Request::new(Verb::Source, Iri::parse("urn:sparql:select").unwrap())
            .with_arg("query", ArgRef::Inline(query.as_bytes().to_vec()))
            .with_arg("graph", ArgRef::Inline(b"urn:cms:graph".to_vec()));
        let (repr, _status) = Resolver::issue(kernel, request).expect("query resolves");
        String::from_utf8(repr.bytes).unwrap()
    }

    fn view(kernel: &Kernel, tag: &str, style: &str) -> String {
        let iri = Iri::parse(format!("urn:cms:view:{tag}")).unwrap();
        let request = Request::new(Verb::Source, iri)
            .with_arg("style", ArgRef::Inline(style.as_bytes().to_vec()));
        let (repr, _status) = Resolver::issue(kernel, request).expect("view resolves");
        String::from_utf8(repr.bytes).unwrap()
    }

    fn resolve_html(kernel: &Kernel, iri: &str, args: &[(&str, &str)]) -> String {
        let mut request = Request::new(Verb::Source, Iri::parse(iri.to_string()).unwrap());
        for (k, v) in args {
            request = request.with_arg(*k, ArgRef::Inline(v.as_bytes().to_vec()));
        }
        let (repr, _status) = Resolver::issue(kernel, request).expect("resolves");
        String::from_utf8(repr.bytes).unwrap()
    }

    #[test]
    fn a_suggested_tag_renders_with_plus_x_and_approve_promotes_it() {
        let (_d, kernel) = kernel_over_fixture();
        // The same overlay store the fixture kernel was built over (see `fixture_kernel`).
        let tags = crate::tagstore::TagPaths::in_dir(_d.path());
        // The quic bookmark's subject IRI (skolemized) — what an overlay triple targets.
        let json = select(
            &kernel,
            "SELECT ?s WHERE { ?s <http://purl.org/dc/elements/1.1/subject> \"quic\" } LIMIT 1",
        );
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let s = v["results"]["bindings"][0]["s"]["value"]
            .as_str()
            .unwrap()
            .to_string();

        // Seed a suggestion on it, then render the quic view: the card shows a pending chip whose
        // +/x buttons carry the book IRI (proving the CONSTRUCT join + `../@rdf:about` in xrust).
        tags.add_suggestion(&s, "networking-suggested");
        let html = view(&kernel, "quic", "catalog");
        assert!(html.contains("networking-suggested"), "chip text: {html}");
        assert!(html.contains("/tag/approve"), "promote button: {html}");
        assert!(html.contains("/tag/reject"), "dismiss button: {html}");
        assert!(html.contains(&s), "hx-vals carries the book IRI: {html}");
        // Every card theme renders the suggestion chip (suggestions ride the shared CONSTRUCT).
        for style in ["mosaic", "agenda"] {
            let h = view(&kernel, "quic", style);
            assert!(
                h.contains("networking-suggested") && h.contains("/tag/approve"),
                "{style} renders the suggestion chip: {h}"
            );
        }

        // Promote it through the endpoint → returns a real tag chip; the store moves it.
        let ap = Request::new(Verb::Sink, Iri::parse("urn:cms:tag-approve").unwrap())
            .with_arg("book", ArgRef::Inline(s.clone().into_bytes()))
            .with_arg("tag", ArgRef::Inline(b"networking-suggested".to_vec()));
        let (chip, _) = Resolver::issue(&kernel, ap).expect("approve resolves");
        let chip = String::from_utf8(chip.bytes).unwrap();
        assert!(
            chip.contains("cms-tag") && chip.contains("networking-suggested"),
            "promoted chip: {chip}"
        );
        assert!(
            crate::tagstore::entries(&tags.suggestions).is_empty(),
            "suggestion left the suggestions overlay"
        );
        assert!(
            crate::tagstore::entries(&tags.approved)
                .iter()
                .any(|e| e.iri == s && e.tag == "networking-suggested"),
            "suggestion landed in the approved overlay"
        );
    }

    /// A decision the overlay refuses to record must not come back as a success. `update` refuses
    /// to rewrite an overlay it cannot read whole (ledger #4028), and promised the refusal is
    /// "reported as not made" — but `urn:cms:tag-approve` and `urn:cms:tag-reject` dropped the
    /// store's answer and returned the approved chip / the empty swap anyway, so the reader saw a
    /// tag promoted (or a suggestion dismissed) that was never written.
    #[test]
    fn a_tag_decision_the_overlay_cannot_record_is_refused_not_reported_done() {
        let (dir, kernel) = kernel_over_fixture();
        let tags = crate::tagstore::TagPaths::in_dir(dir.path());
        let book = "urn:cms:bookmark:unrecordable";
        tags.add_suggestion(book, "pending");
        // One byte that is not UTF-8: the strict reader refuses the file, so nothing is written.
        for overlay in [&tags.approved, &tags.dismissed] {
            let mut bytes =
                b"<urn:cms:bookmark:kept> <http://purl.org/dc/elements/1.1/subject> \"rust\" .\n"
                    .to_vec();
            bytes.push(0xFF);
            std::fs::write(overlay, bytes).unwrap();
        }
        for action in ["urn:cms:tag-approve", "urn:cms:tag-reject"] {
            let req = Request::new(Verb::Sink, Iri::parse(action).unwrap())
                .with_arg("book", ArgRef::Inline(book.as_bytes().to_vec()))
                .with_arg("tag", ArgRef::Inline(b"pending".to_vec()));
            let answer = Resolver::issue(&kernel, req);
            assert!(
                answer.is_err(),
                "{action} reported success though nothing was recorded: {:?}",
                answer.map(|(r, _)| String::from_utf8_lossy(&r.bytes).into_owned())
            );
        }
        assert!(
            crate::tagstore::entries(&tags.suggestions)
                .iter()
                .any(|e| e.iri == book && e.tag == "pending"),
            "the suggestion is still pending, so the reader can try again"
        );
    }

    #[test]
    fn a_select_over_the_cms_graph_finds_a_tagged_bookmark() {
        let (_dir, kernel) = kernel_over_fixture();
        // The bookmark is skolemized; its URL rides as dc:identifier — join through it.
        let json = select(
            &kernel,
            "SELECT ?url WHERE { \
               ?s <http://purl.org/dc/elements/1.1/subject> \"quic\" ; \
                  <http://purl.org/dc/elements/1.1/identifier> ?url }",
        );
        assert!(
            json.contains("quicwg.org"),
            "expected the QUIC bookmark in results, got: {json}"
        );
        assert!(
            !json.contains("webassembly.org"),
            "the wasm bookmark should not match a quic query, got: {json}"
        );
    }

    #[test]
    fn a_tag_view_renders_html_cards_through_a_stylesheet() {
        let (_dir, kernel) = kernel_over_fixture();
        // Full pipeline: fixture → graph → CONSTRUCT → RDF/XML → xrust XSLT → htmx.
        let html = view(&kernel, "quic", "catalog");
        assert!(html.contains("class='cms-card'"), "{html}");
        assert!(html.contains("https://quicwg.org"), "{html}");
        // External bookmark links open in a new tab so the reading room (and its session)
        // is never left — clicking a bookmark must not blow away the passkey login.
        assert!(
            html.contains("target='_blank'"),
            "title opens a new tab: {html}"
        );
        assert!(
            html.contains("urn:cms:view:networking"),
            "tag chips link to co-tags: {html}"
        );
        assert!(
            !html.contains("webassembly.org"),
            "only quic-tagged resources: {html}"
        );
    }

    #[test]
    fn a_card_view_carries_a_context_header_and_a_restyle_sort_toolbar() {
        let (_dir, kernel) = kernel_over_fixture();
        let html = resolve_html(&kernel, "urn:cms:view:quic", &[("style", "mosaic")]);
        // Context header: the tag label + a clear control back to the tag index.
        assert!(
            html.contains("class=\"cms-facet-label\">#quic<"),
            "facet shows the tag: {html}"
        );
        assert!(
            html.contains("class=\"cms-facet-clear\" hx-get=\"/r/urn:cms:tags\""),
            "clear returns to the tag index: {html}"
        );
        // Toolbar: the current style is a pressed button that requests nothing; an alternative overrides only `style` via its own
        // hx-vals (dir/type/q ride the inherited wrapper), and re-requests the same view IRI.
        assert!(
            html.contains(
                "<button class=\"cms-seg-btn is-active\" type=\"button\" aria-pressed=\"true\">Mosaic</button>"
            ),
            "the active style is pressed and inert: {html}"
        );
        assert!(
            html.contains(
                "<button class=\"cms-seg-btn\" type=\"button\" aria-pressed=\"false\" \
                 hx-get=\"/r/urn:cms:view:quic\" hx-vals='{\"style\":\"catalog\"}'>Catalog</button>"
            ),
            "restyle overrides only style: {html}"
        );
        // Sort: default asc is active; Z→A overrides only `dir`.
        assert!(
            html.contains(
                "<button class=\"cms-seg-btn is-active\" type=\"button\" aria-pressed=\"true\">A\u{2192}Z</button>"
            ),
            "ascending is the default active sort: {html}"
        );
        assert!(
            html.contains("hx-vals='{\"dir\":\"desc\"}'>Z\u{2192}A</button>"),
            "resort overrides only dir: {html}"
        );
    }

    #[test]
    fn the_stylesheet_resource_swaps_the_skin() {
        let (_dir, kernel) = kernel_over_fixture();
        // Same view, same graph — only the named stylesheet differs.
        assert!(
            view(&kernel, "quic", "catalog").contains("flex-direction:column"),
            "catalog stacks"
        );
        assert!(
            view(&kernel, "quic", "mosaic").contains("display:grid"),
            "mosaic grids"
        );
    }

    #[test]
    fn deep_pagination_past_the_page_size_does_not_panic() {
        // Regression: a single `LIMIT 60 OFFSET 120` panicked oxigraph's sparopt optimizer
        // (`length - start` underflow) — so page 3+ crashed the connection. paged_subquery
        // splits OFFSET/LIMIT across two slices to dodge it.
        let dir = tempfile::tempdir().unwrap();
        let bm = dir.path().join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        let n = PAGE_SIZE * 2 + 10; // 130 → page 3 (offset 120) holds 10
        let mut org = String::from("* Bookmarks\n");
        for i in 0..n {
            org.push_str(&format!(
                "** [[https://ex.com/{i:03}][Item {i:03}]]\n   :PROPERTIES:\n   :TAGS: deep\n   :END:\n"
            ));
        }
        std::fs::write(&bm, org).unwrap();
        let kernel = build_cms_kernel_with(
            dir.path().to_path_buf(),
            None,
            None,
            None,
            crate::tagstore::TagPaths::in_dir(dir.path()),
            None,
        );

        let off = (PAGE_SIZE * 2).to_string();
        let p3 = resolve_html(
            &kernel,
            "urn:cms:view:deep",
            &[("style", "catalog"), ("offset", &off)],
        );
        assert_eq!(
            p3.matches("class='cms-card'").count(),
            n - PAGE_SIZE * 2,
            "page 3 is the 10-item remainder (and did not panic)"
        );
        assert!(
            p3.contains(&format!("121–{n} of {n}")),
            "range on page 3: {p3}"
        );
        assert!(
            p3.contains("Item 120") && !p3.contains("Item 119"),
            "correct slice: {p3}"
        );
    }

    #[test]
    fn the_pager_reflects_position_in_the_result_set() {
        let iri = "urn:cms:view:x";
        // Fits on one page → no pager at all.
        assert_eq!(pager_html(iri, 0, PAGE_SIZE), "");
        assert_eq!(pager_html(iri, 0, 5), "");
        // First page of many: first+prev dimmed, next+last live (htmx hx-get), range shown.
        let first = pager_html(iri, 0, 200);
        assert!(
            first.contains("cms-page cms-page-off\">« first")
                && first.contains("cms-page cms-page-off\">‹ prev"),
            "first + prev disabled on page 1: {first}"
        );
        assert!(
            first.contains(&format!("hx-get=\"/r/{iri}?offset={PAGE_SIZE}\">next")),
            "next jumps a page over htmx: {first}"
        );
        // last-page offset for 200 items at size 60 → 180.
        assert!(
            first.contains(&format!("hx-get=\"/r/{iri}?offset=180\">last »")),
            "last jumps to the final page: {first}"
        );
        assert!(first.contains(&format!("1–{PAGE_SIZE} of 200")), "{first}");
        // A middle page: every edge live (first→0, prev→0, next→120, last→180).
        let mid = pager_html(iri, PAGE_SIZE, 200);
        assert!(
            mid.contains(&format!("hx-get=\"/r/{iri}?offset=0\">« first")),
            "{mid}"
        );
        assert!(
            mid.contains(&format!("hx-get=\"/r/{iri}?offset=0\">‹ prev")),
            "{mid}"
        );
        assert!(
            mid.contains(&format!(
                "hx-get=\"/r/{iri}?offset={}\">next",
                PAGE_SIZE * 2
            )),
            "{mid}"
        );
        assert!(
            mid.contains(&format!("hx-get=\"/r/{iri}?offset=180\">last »")),
            "{mid}"
        );
        // The last page: next+last dimmed, first live.
        let last = pager_html(iri, 180, 200);
        assert!(
            last.contains("cms-page cms-page-off\">next")
                && last.contains("cms-page cms-page-off\">last »"),
            "next + last disabled on the last page: {last}"
        );
        assert!(
            last.contains(&format!("hx-get=\"/r/{iri}?offset=0\">« first")),
            "first live: {last}"
        );
        assert!(last.contains("181–200 of 200"), "{last}");
    }

    #[test]
    fn a_large_tag_view_pages_through_its_resources() {
        let dir = tempfile::tempdir().unwrap();
        let bm = dir.path().join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        let n = PAGE_SIZE + 5; // 65 → two pages, a short second one
        let mut org = String::from("* Bookmarks\n");
        for i in 0..n {
            org.push_str(&format!(
                "** [[https://ex.com/{i:03}][Item {i:03}]]\n   :PROPERTIES:\n   :TAGS: paged\n   :END:\n"
            ));
        }
        std::fs::write(&bm, org).unwrap();
        let kernel = build_cms_kernel_with(
            dir.path().to_path_buf(),
            None,
            None,
            None,
            crate::tagstore::TagPaths::in_dir(dir.path()),
            None,
        );

        // Page 1: a full page of cards; the pager offers next but not prev.
        let p1 = resolve_html(&kernel, "urn:cms:view:paged", &[("style", "catalog")]);
        assert_eq!(
            p1.matches("class='cms-card'").count(),
            PAGE_SIZE,
            "page 1 is a full page"
        );
        assert!(
            p1.contains(&format!("1–{PAGE_SIZE} of {n}")),
            "range on page 1: {p1}"
        );
        assert!(
            p1.contains(&format!(
                "hx-get=\"/r/urn:cms:view:paged?offset={PAGE_SIZE}\">next"
            )),
            "next offered over htmx: {p1}"
        );
        assert!(
            p1.contains("cms-page cms-page-off\">‹ prev"),
            "no prev on page 1"
        );

        // Page 2: the remainder; a prev, no next.
        let off = PAGE_SIZE.to_string();
        let p2 = resolve_html(
            &kernel,
            "urn:cms:view:paged",
            &[("style", "catalog"), ("offset", &off)],
        );
        assert_eq!(
            p2.matches("class='cms-card'").count(),
            n - PAGE_SIZE,
            "page 2 is the remainder"
        );
        assert!(
            p2.contains("hx-get=\"/r/urn:cms:view:paged?offset=0\">‹ prev"),
            "prev back to page 1: {p2}"
        );
        // The fragment carries the view context as an inherited hx-vals wrapper.
        assert!(
            p2.contains("class=\"cms-view\" hx-vals="),
            "context wrapper: {p2}"
        );
        assert!(
            p2.contains("cms-page cms-page-off\">next"),
            "no next on the last page"
        );
        // Title-ordered, non-overlapping: the first item is only on page 1.
        assert!(
            p1.contains("Item 000") && !p2.contains("Item 000"),
            "pages must not overlap"
        );
    }

    #[test]
    fn a_view_sorts_by_title_ascending_or_descending() {
        let dir = tempfile::tempdir().unwrap();
        let bm = dir.path().join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(
            &bm,
            "* Bookmarks\n\
             ** [[https://a.example][Alpha]]\n   :PROPERTIES:\n   :TAGS: sorted\n   :END:\n\
             ** [[https://z.example][Zulu]]\n   :PROPERTIES:\n   :TAGS: sorted\n   :END:\n\
             ** [[https://m.example][Mike]]\n   :PROPERTIES:\n   :TAGS: sorted\n   :END:\n",
        )
        .unwrap();
        let kernel = build_cms_kernel_with(
            dir.path().to_path_buf(),
            None,
            None,
            None,
            crate::tagstore::TagPaths::in_dir(dir.path()),
            None,
        );

        // Every card theme lays the page out in the asked-for order, all three cards of it: the
        // order is applied by the stylesheet, so each one is checked (a CONSTRUCT answer has no
        // order of its own, see `sort_construct`).
        let at = |html: &str, title: &str| {
            html.find(title)
                .unwrap_or_else(|| panic!("{title} missing: {html}"))
        };
        for style in CARD_STYLES {
            // Ascending (the default): Alpha, Mike, Zulu.
            let asc = resolve_html(
                &kernel,
                "urn:cms:view:sorted",
                &[("style", style), ("dir", "asc")],
            );
            assert!(
                at(&asc, "Alpha") < at(&asc, "Mike") && at(&asc, "Mike") < at(&asc, "Zulu"),
                "{style}: asc renders Alpha, Mike, Zulu: {asc}"
            );
            // Descending: the same graph, order flipped.
            let desc = resolve_html(
                &kernel,
                "urn:cms:view:sorted",
                &[("style", style), ("dir", "desc")],
            );
            assert!(
                at(&desc, "Zulu") < at(&desc, "Mike") && at(&desc, "Mike") < at(&desc, "Alpha"),
                "{style}: desc renders Zulu, Mike, Alpha: {desc}"
            );
        }
    }

    #[test]
    fn presentations_are_browsable_by_type_and_venue_tag() {
        // A minimal bookmarks source so the union graph assembles.
        let src = tempfile::tempdir().unwrap();
        let bm = src.path().join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(
            &bm,
            "* Bookmarks\n** [[https://x][X]]\n   :PROPERTIES:\n   :TAGS: misc\n   :END:\n",
        )
        .unwrap();
        // A deck under a venue path → a free `#uberconf` tag, plus an authored topic tag
        // from its built JSON-LD (`genomics`). The title slide's H1 supplies the title; its
        // `.tag` span is deliberately NOT read (that's presentation, not semantics).
        let pres = tempfile::tempdir().unwrap();
        let deck = pres.path().join("conferences/nfjs/uberconf/2026/quant-bio");
        std::fs::create_dir_all(deck.join("slides")).unwrap();
        std::fs::create_dir_all(deck.join("dist")).unwrap();
        std::fs::write(deck.join("deck.toml"), "title = \"x\"\n").unwrap();
        std::fs::write(
            deck.join("slides/00-title.md"),
            "# Quantitative Biology\n\n<span class=\"tag ink\">ignored-span</span>\n",
        )
        .unwrap();
        std::fs::write(
            deck.join("dist/index.html"),
            "<script type=\"application/ld+json\">{\
             \"@context\":{\"dc\":\"http://purl.org/dc/elements/1.1/\",\
             \"cms\":\"https://ikigai-rs.dev/ns/cms#\",\"title\":\"dc:title\",\
             \"tags\":{\"@id\":\"dc:subject\",\"@container\":\"@set\"}},\
             \"@type\":\"cms:Presentation\",\"title\":\"Quantitative Biology\",\
             \"tags\":[\"genomics\"]}</script>",
        )
        .unwrap();

        let kernel = build_cms_kernel_with(
            src.path().to_path_buf(),
            None,
            Some(crate::presentations::Presentations {
                root: pres.path().to_path_buf(),
                base_url: None,
            }),
            None,
            crate::tagstore::TagPaths::in_dir(src.path()),
            None,
        );

        // The type facet lists the deck as a Presentation.
        let by_type = resolve_html(
            &kernel,
            "urn:cms:type:presentation",
            &[("style", "catalog")],
        );
        assert!(
            by_type.contains("Quantitative Biology"),
            "deck in the presentations type view: {by_type}"
        );
        // The venue tag reaches it — the Uberconf navigation path, free from the directory.
        let by_venue = resolve_html(&kernel, "urn:cms:view:uberconf", &[("style", "catalog")]);
        assert!(
            by_venue.contains("Quantitative Biology"),
            "deck reachable by #uberconf: {by_venue}"
        );
        // An authored (JSON-LD) topic tag reaches it; the ignored `.tag` span does not.
        let by_tag = resolve_html(&kernel, "urn:cms:view:genomics", &[("style", "catalog")]);
        assert!(
            by_tag.contains("Quantitative Biology"),
            "deck reachable by its authored JSON-LD tag: {by_tag}"
        );
        let by_span = resolve_html(
            &kernel,
            "urn:cms:view:ignored-span",
            &[("style", "catalog")],
        );
        assert!(
            !by_span.contains("Quantitative Biology"),
            "the .tag span must NOT be a browsable tag: {by_span}"
        );
    }

    #[test]
    fn a_tag_view_scoped_to_a_type_filters_to_that_type() {
        // A bookmark and a presentation share the tag "science". A scoped tag view must
        // show only the scoped kind — the label↔query bug was `type=presentation` silently
        // dropping the filter (showing the bookmark too) while the header said "Presentations".
        let src = tempfile::tempdir().unwrap();
        let bm = src.path().join("old-org/pinboard-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(
            &bm,
            "* Bookmarks\n** [[https://sci.example][Science Bookmark]]\n   \
             :PROPERTIES:\n   :TAGS: science\n   :END:\n",
        )
        .unwrap();
        let pres = tempfile::tempdir().unwrap();
        let deck = pres.path().join("conferences/nfjs/sci-talk");
        std::fs::create_dir_all(deck.join("slides")).unwrap();
        std::fs::create_dir_all(deck.join("dist")).unwrap();
        std::fs::write(deck.join("deck.toml"), "title = \"x\"\n").unwrap();
        std::fs::write(deck.join("slides/00-title.md"), "# Science Talk\n").unwrap();
        std::fs::write(
            deck.join("dist/index.html"),
            "<script type=\"application/ld+json\">{\
             \"@context\":{\"dc\":\"http://purl.org/dc/elements/1.1/\",\
             \"cms\":\"https://ikigai-rs.dev/ns/cms#\",\"title\":\"dc:title\",\
             \"tags\":{\"@id\":\"dc:subject\",\"@container\":\"@set\"}},\
             \"@type\":\"cms:Presentation\",\"title\":\"Science Talk\",\
             \"tags\":[\"science\"]}</script>",
        )
        .unwrap();

        let kernel = build_cms_kernel_with(
            src.path().to_path_buf(),
            None,
            Some(crate::presentations::Presentations {
                root: pres.path().to_path_buf(),
                base_url: None,
            }),
            None,
            crate::tagstore::TagPaths::in_dir(src.path()),
            None,
        );

        // Unscoped: both the bookmark and the presentation.
        let all = resolve_html(&kernel, "urn:cms:view:science", &[("style", "catalog")]);
        assert!(
            all.contains("Science Bookmark") && all.contains("Science Talk"),
            "unscoped shows both: {all}"
        );
        // Each card carries its kind (cms:kind → data-kind) for per-type colouring.
        assert!(
            all.contains("data-kind='presentation'") && all.contains("data-kind='bookmark'"),
            "cards are tagged by kind: {all}"
        );
        // Scoped to presentation: ONLY the presentation (the fix).
        let as_pres = resolve_html(
            &kernel,
            "urn:cms:view:science",
            &[("style", "catalog"), ("type", "presentation")],
        );
        assert!(
            as_pres.contains("Science Talk"),
            "presentation present: {as_pres}"
        );
        assert!(
            !as_pres.contains("Science Bookmark"),
            "the bookmark is filtered out when scoped to presentation: {as_pres}"
        );
        // Scoped to bookmark: only the bookmark.
        let as_bm = resolve_html(
            &kernel,
            "urn:cms:view:science",
            &[("style", "catalog"), ("type", "bookmark")],
        );
        assert!(
            as_bm.contains("Science Bookmark") && !as_bm.contains("Science Talk"),
            "bookmark scope shows only the bookmark: {as_bm}"
        );
    }

    #[test]
    fn the_bookmarks_source_path_is_overridable() {
        // A bookmarks file at a NON-default sub-path (CMS_BOOKMARKS points here).
        let src = tempfile::tempdir().unwrap();
        let bm = src.path().join("custom/my-bookmarks.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(
            &bm,
            "* Bookmarks\n** [[https://ovr.example][Override Works]]\n   \
             :PROPERTIES:\n   :TAGS: overridden\n   :END:\n",
        )
        .unwrap();
        // Nothing at the default `old-org/pinboard-bookmarks.org`; the override supplies it.
        let kernel = build_cms_kernel_with(
            src.path().to_path_buf(),
            None,
            None,
            Some("custom/my-bookmarks.org".to_string()),
            crate::tagstore::TagPaths::in_dir(src.path()),
            None,
        );
        let html = resolve_html(&kernel, "urn:cms:view:overridden", &[("style", "catalog")]);
        assert!(
            html.contains("Override Works"),
            "reads the overridden bookmarks path: {html}"
        );
    }

    /// A configured bookmarks path ikigai-fs 0.7 reads only in its one spelling: it decodes the
    /// jail's `path` binding and refuses a raw space or a raw `é`, so the room names the file
    /// through `ikigai_fs::encode_file_path`. Unencoded, `Iri::parse` refused the name outright.
    #[test]
    fn a_bookmarks_path_with_a_space_and_non_ascii_is_read() {
        let src = tempfile::tempdir().unwrap();
        let bm = src.path().join("Org notes/signets café.org");
        std::fs::create_dir_all(bm.parent().unwrap()).unwrap();
        std::fs::write(
            &bm,
            "* Bookmarks\n** [[https://enc.example][Encoded Works]]\n   \
             :PROPERTIES:\n   :TAGS: encoded\n   :END:\n",
        )
        .unwrap();
        let kernel = build_cms_kernel_with(
            src.path().to_path_buf(),
            None,
            None,
            Some("Org notes/signets café.org".to_string()),
            crate::tagstore::TagPaths::in_dir(src.path()),
            None,
        );
        let html = resolve_html(&kernel, "urn:cms:view:encoded", &[("style", "catalog")]);
        assert!(
            html.contains("Encoded Works"),
            "reads the bookmarks file the config names: {html}"
        );
    }

    #[test]
    fn the_tag_axis_joins_across_entries() {
        let (_dir, kernel) = kernel_over_fixture();
        // Every tagged subject — proves the graph assembled and is queryable as a whole.
        let json = select(
            &kernel,
            "SELECT (COUNT(DISTINCT ?s) AS ?n) \
             WHERE { ?s <http://purl.org/dc/elements/1.1/subject> ?t }",
        );
        assert!(
            json.contains('2'),
            "expected 2 tagged bookmarks, got: {json}"
        );
    }

    #[test]
    fn the_view_chain_enforces_capabilities() {
        use ikigai_core::Capability;
        let (_dir, kernel) = kernel_over_fixture();
        let iri = || Iri::parse("urn:cms:view:quic").unwrap();
        // The whole view chain bottoms out in an fs read of the source jail, which the
        // FileEndpoint gates on the session capability. Under root it's allowed → the
        // view resolves. This is the boundary rung 3's clamp will enforce per-principal.
        assert!(
            Resolver::issue_as(
                &kernel,
                Request::new(Verb::Source, iri()),
                &Capability::root()
            )
            .is_ok(),
            "root resolves the view"
        );
        // Under a capability that doesn't grant the source read, the fs endpoint denies
        // and the whole view fails — so clamping the session cap down actually gates it.
        let restricted = Capability::scoped(["urn:cap:cms:nothing"]);
        assert!(
            Resolver::issue_as(&kernel, Request::new(Verb::Source, iri()), &restricted).is_err(),
            "a cap without the source read is denied"
        );
    }

    #[test]
    fn search_matches_titles_case_insensitively_and_renders_cards() {
        let (_dir, kernel) = kernel_over_fixture();
        let html = resolve_html(&kernel, "urn:cms:search", &[("q", "quic")]);
        assert!(html.contains("https://quicwg.org"), "title match: {html}");
        assert!(
            !html.contains("webassembly.org"),
            "non-matching title excluded: {html}"
        );
        // Case-insensitive: "ASSEMBLY" finds "WebAssembly".
        let html2 = resolve_html(&kernel, "urn:cms:search", &[("q", "ASSEMBLY")]);
        assert!(
            html2.contains("https://webassembly.org"),
            "case-insensitive: {html2}"
        );
    }

    fn render_via_xslt(kernel: &Kernel, content: &str, style: &str) -> String {
        let request = Request::new(Verb::Source, Iri::parse("urn:xslt:transform").unwrap())
            .with_arg("content", ArgRef::Inline(content.as_bytes().to_vec()))
            .with_arg(
                "stylesheet",
                ArgRef::Inline(format!("urn:cms:style:{style}").into_bytes()),
            );
        let (repr, _status) = Resolver::issue(kernel, request).expect("xslt resolves");
        String::from_utf8(repr.bytes).unwrap()
    }

    /// The text nodes of an XSLT stylesheet that xrust drops and a reader would expect kept:
    /// ones made only of whitespace that sit inside `<xsl:text>`, or that hold a no-break space
    /// (`&#160;`, `&#xA0;` or a literal U+00A0).
    ///
    /// Ledger #1693, measured on xrust 2.2.0 through `urn:xslt:transform`:
    /// `<b>a</b><xsl:text> </xsl:text><b>b</b>` renders `<b>a</b><b>b</b>`, and so does `&#160;`
    /// in place of the space, inside `<xsl:text>` or not. Two defects in xrust's stylesheet stripping, both still
    /// in 2.3.0: the loop over the preserve list sets the STRIP score, so `xsl:text` is never
    /// preserved, and the whitespace test is `str::trim`, which counts U+00A0 while XML
    /// whitespace is only space, tab, CR and LF. A whitespace-only text node OUTSIDE
    /// `<xsl:text>` is stripped by every XSLT processor (XSLT 1.0 section 3.4), so it is not
    /// listed here: nobody can rely on it. A space survives inside non-whitespace text (`<xsl:text>
    /// · </xsl:text>`, `<xsl:value-of/> resources`) or from `<xsl:value-of select="' '"/>`.
    fn dropped_whitespace_text(xsl: &str) -> Vec<String> {
        // Comments first: the stylesheets' comments quote markup (`an <a> with no href`).
        let mut text = String::new();
        let mut rest = xsl;
        while let Some(start) = rest.find("<!--") {
            text.push_str(&rest[..start]);
            rest = rest[start..]
                .find("-->")
                .map_or("", |end| &rest[start + end + 3..]);
        }
        text.push_str(rest);

        let nbsp = |s: &str| {
            s.replace("&#160;", "\u{a0}")
                .replace("&#xA0;", "\u{a0}")
                .replace("&#xa0;", "\u{a0}")
        };
        let mut found = Vec::new();
        let mut in_xsl_text = false;
        for piece in text.split('<').skip(1) {
            // `piece` is one tag up to its `>`, then the text node after it.
            let Some((tag, after)) = piece.split_once('>') else {
                continue;
            };
            if tag.starts_with("xsl:text") && !tag.ends_with('/') {
                in_xsl_text = true;
            } else if tag.starts_with("/xsl:text") {
                in_xsl_text = false;
            }
            let node = nbsp(after);
            let blank = !node.is_empty() && node.chars().all(char::is_whitespace);
            let holds_nbsp = node.contains('\u{a0}');
            if blank && (in_xsl_text || holds_nbsp) {
                found.push(format!("<{tag}>{after:?}"));
            }
        }
        found
    }

    /// Ledger #1693: no stylesheet the room serves relies on a text node xrust drops, so no view
    /// renders two words run together. Reads every file in `styles/`, so a new one is covered.
    #[test]
    fn no_stylesheet_relies_on_whitespace_that_xrust_drops() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("styles");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).expect("styles/ is readable") {
            let path = entry.expect("a directory entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("xsl") {
                continue;
            }
            let xsl = std::fs::read_to_string(&path).expect("a stylesheet reads as UTF-8");
            let found = dropped_whitespace_text(&xsl);
            assert!(
                found.is_empty(),
                "{}: xrust drops these text nodes, so the space never renders; put the space \
                 inside non-whitespace text or use <xsl:value-of select=\"' '\"/>: {found:?}",
                path.display()
            );
            checked += 1;
        }
        assert!(
            checked >= 7,
            "read {checked} stylesheets from {}",
            dir.display()
        );

        // The scan itself: it finds each shape xrust drops, and passes the ones that render.
        assert_eq!(
            dropped_whitespace_text("<b>a</b><xsl:text> </xsl:text><b>b</b>").len(),
            1
        );
        assert_eq!(dropped_whitespace_text("<b>a</b>&#160;<b>b</b>").len(), 1);
        assert_eq!(
            dropped_whitespace_text("<xsl:text>&#xA0;</xsl:text>").len(),
            1
        );
        assert!(dropped_whitespace_text("<xsl:text> · </xsl:text>").is_empty());
        assert!(dropped_whitespace_text("<p>\n  <b>a</b>\n</p>").is_empty());
        assert!(dropped_whitespace_text("<!-- <xsl:text> </xsl:text> -->").is_empty());
    }

    /// The shared HTML vectors (FND-H, ledger #1813): `tests/vectors/html_vectors.json` is a
    /// VERBATIM copy of ikigai-fn's `tests/vectors/html_vectors.json` at ikigai-fn commit
    /// aebf30a3571244ae747b5bb59b5752bb5903f6ad (main after PR 35).
    /// The XSLT port runs the escaping and link cases below; it has no form parser or percent
    /// decoder and does not run the form_pairs or percent_decode cases. To pick up new vectors,
    /// copy that file again, unedited, and update the digest below; it stays `eol=lf` through
    /// `.gitattributes`.
    const HTML_VECTORS: &str = include_str!("../tests/vectors/html_vectors.json");
    const HTML_VECTORS_SHA256: &str =
        "c95bbaa0c2ff292f5063a28ee71a427472b0d3459107720ced746b94421a8824";

    #[test]
    fn the_html_vectors_are_the_pinned_ikigai_fn_copy_byte_for_byte() {
        use sha2::{Digest, Sha256};
        let digest: String = Sha256::digest(HTML_VECTORS.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            digest, HTML_VECTORS_SHA256,
            "tests/vectors/html_vectors.json is not the pinned ikigai-fn copy; copy it again \
             verbatim (no header, LF endings) and update the digest with the commit it came from"
        );
    }

    /// Whether `s` can ride in an XML 1.0 document at all. A C0 control other than tab, line feed
    /// and carriage return cannot, not even as a character reference, so no value the views
    /// receive (every one arrives as XML) can hold one: those vectors have no stylesheet case.
    fn xml_representable(s: &str) -> bool {
        s.chars()
            .all(|c| c >= ' ' || matches!(c, '\t' | '\n' | '\r'))
    }

    /// The vectors the `safe-link` template cannot answer as the shared rule does, each for a
    /// reason in xrust rather than in the template. The test fails if one of these starts
    /// agreeing, so the list can only shrink.
    ///
    /// - A LEADING no-break space: the shared rule refuses it (a browser does not strip U+00A0,
    ///   so the target is not `https://…`), but xrust's `normalize-space` trims it (its
    ///   whitespace handling counts U+00A0 elsewhere too, ledger #1693), and no XPath literal can
    ///   name it to tell it apart:
    ///   xrust reads `&#160;`, and a literal U+00A0, in a stylesheet attribute as a space. The
    ///   template links, with the target unchanged, which a browser reads as a relative path on
    ///   the room's own origin: not a script and not another host.
    const XSL_KNOWN_DIFFERENCES: &[&str] = &["\u{a0}https://example.org/"];

    /// `s` as XML element text that parses back to exactly `s`: carriage return goes as a
    /// character reference, since a parser reads a literal one as a line feed.
    fn xml_text_exact(s: &str) -> String {
        let mut out = String::new();
        for c in s.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '\r' => out.push_str("&#13;"),
                c => out.push(c),
            }
        }
        out
    }

    /// The link rule's two implementations give the shared vectors' answers for every target:
    /// `ikigai_fn::html::safe_href` for markup built in Rust, and the `safe-link` template every
    /// view calls (styles/links.xsl), here through a catalog card, whose title links to the
    /// resource's `dc:identifier`. Every case is run; every disagreement is reported at once.
    ///
    /// The target rides as ELEMENT text, as a card's identifier does in the views' RDF/XML. An
    /// attribute cannot carry every vector into xrust: its parser reads a tab or newline
    /// character reference in an attribute value as a space and trims a leading no-break space,
    /// so `url="/&#9;/host"` reaches the review's template as `/ /host` (a same-origin path, and
    /// the shared rule's answer for that value too).
    #[test]
    fn the_stylesheet_link_rule_gives_the_shared_vectors_answers() {
        let doc: serde_json::Value = serde_json::from_str(HTML_VECTORS).expect("vectors are JSON");
        let cases = doc["safe_href"].as_array().expect("a safe_href section");
        assert!(cases.len() >= 40, "{} safe_href cases", cases.len());
        let (_dir, kernel) = kernel_over_fixture();
        let mut failures = Vec::new();
        let mut run = 0;
        for case in cases {
            let url = case["in"].as_str().expect("a string input");
            let want = case["out"].as_str();
            let why = case["why"].as_str().unwrap_or("");
            if ikigai_fn::html::safe_href(url) != want {
                failures.push(format!("ikigai_fn::html::safe_href({url:?}) ({why})"));
            }
            if !xml_representable(url) {
                continue;
            }
            run += 1;
            let card = format!(
                "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
                 xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\
                 <rdf:Description rdf:about=\"urn:cms:bookmark:x\">\
                 <dc:title>The Title</dc:title><dc:identifier>{}</dc:identifier>\
                 </rdf:Description></rdf:RDF>",
                xml_text_exact(url)
            );
            let html = render_via_xslt(&kernel, &card, "catalog");
            let linked = html.contains("<a class='cms-title'");
            let known = XSL_KNOWN_DIFFERENCES.contains(&url);
            if (linked != want.is_some()) != known {
                failures.push(format!(
                    "stylesheet on {url:?} ({why}): linked = {linked}, want {want:?}{}",
                    if known {
                        " (listed as a known difference, and it no longer differs: drop it)"
                    } else {
                        ""
                    }
                ));
            }
            if !html.contains(">The Title<") {
                failures.push(format!("{url:?}: the title shows either way: {html}"));
            }
        }
        assert!(run >= 40, "ran {run} stylesheet cases");
        assert!(
            failures.is_empty(),
            "{} case(s) differ from the shared vectors:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// The `<style>` bodies [`style_blocks`] reads from the authored stylesheets are exactly what
    /// the views render, so the page's Content-Security-Policy, which hashes the former, admits
    /// the latter. A rule with a character the serializer would escape (`&`, `<`, `>`, `'`, `"`)
    /// breaks this: since ikigai-xslt 0.11 (reached in the core 0.5 cascade) `method="html"`
    /// refuses such a `<style>` outright, so every view in that style would answer an error.
    #[test]
    fn a_view_renders_its_style_block_as_authored() {
        let (_dir, kernel) = kernel_over_fixture();
        let blocks = style_blocks();
        assert_eq!(blocks.len(), STYLE_NAMES.len(), "one block per stylesheet");
        let rendered = [
            resolve_html(&kernel, "urn:cms:tags", &[]),
            resolve_html(&kernel, "urn:cms:types", &[]),
            render_via_xslt(
                &kernel,
                "<recent xmlns=\"urn:cms:recent#\"><empty/></recent>",
                "recent",
            ),
            render_via_xslt(
                &kernel,
                "<review xmlns=\"urn:cms:review#\"><empty/></review>",
                "review",
            ),
            view(&kernel, "quic", "catalog"),
            view(&kernel, "quic", "mosaic"),
            view(&kernel, "quic", "agenda"),
        ];
        for html in &rendered {
            let open = html.find("<style>").expect("a style block") + "<style>".len();
            let close = open + html[open..].find("</style>").expect("closed");
            let body = &html[open..close];
            assert!(
                blocks.contains(&body),
                "rendered style is not an authored block: {body}"
            );
        }
    }

    /// Ledger #1693: the spaces the room's views do emit survive xrust. Each lives inside
    /// non-whitespace text: the count line's ` resources` after a number, in each card style,
    /// and the ` · ` between a dead link's reason and its age in the review.
    #[test]
    fn the_spaces_a_view_renders_survive_the_transform() {
        let (_dir, kernel) = kernel_over_fixture();
        let cards = "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
             xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\
             <rdf:Description rdf:about=\"urn:x:1\"><dc:title>One</dc:title></rdf:Description>\
             <rdf:Description rdf:about=\"urn:x:2\"><dc:title>Two</dc:title></rdf:Description>\
             </rdf:RDF>";
        for style in ["catalog", "mosaic", "agenda"] {
            let html = render_via_xslt(&kernel, cards, style);
            assert!(html.contains(">2 resources<"), "{style}: {html}");
        }
        let review = "<review xmlns=\"urn:cms:review#\">\
             <section label=\"Gone\" action=\"urn:cms:purge:gone\" cta=\"Remove all\">\
             <item status=\"gone\" url=\"https://example.org/a\" title=\"A\" reason=\"HTTP 404\" \
             age=\"9d\" enc=\"https%3A%2F%2Fexample.org%2Fa\"/>\
             </section></review>";
        let html = render_via_xslt(&kernel, review, "review");
        assert!(html.contains("HTTP 404 · 9d"), "review: {html}");
    }

    #[test]
    fn the_recent_stylesheet_renders_the_trail_and_the_empty_state() {
        let (_dir, kernel) = kernel_over_fixture();
        // A trail item (custom urn:cms:recent# namespace) → a clickable row re-opening it.
        let html = render_via_xslt(
            &kernel,
            "<recent xmlns=\"urn:cms:recent#\"><item iri=\"urn:cms:view:quic\">#quic</item></recent>",
            "recent",
        );
        assert!(html.contains("urn:cms:view:quic"), "row links back: {html}");
        assert!(html.contains("#quic"), "row is labeled: {html}");
        // The empty trail is its own element → a hint, no conditionals needed.
        let empty = render_via_xslt(
            &kernel,
            "<recent xmlns=\"urn:cms:recent#\"><empty/></recent>",
            "recent",
        );
        assert!(empty.contains("Nothing viewed yet"), "empty hint: {empty}");
    }

    #[test]
    fn the_tag_index_renders_clickable_chips_with_counts() {
        let (_dir, kernel) = kernel_over_fixture();
        // SPARQL-results XML (SELECT with counts) → the `tags` stylesheet → chips.
        let html = resolve_html(&kernel, "urn:cms:tags", &[]);
        assert!(
            html.contains("urn:cms:view:quic"),
            "quic chip links: {html}"
        );
        assert!(
            html.contains("urn:cms:view:wasm"),
            "wasm chip links: {html}"
        );
        assert!(
            html.contains("class='cms-tag'"),
            "rendered as chips: {html}"
        );
    }

    #[test]
    fn books_join_the_graph_typed_and_render_with_authors() {
        let (_dir, kernel) = fixture_kernel(true);
        // Zotero → normalized into the unified graph as cms:Book with title + creator.
        let json = select(
            &kernel,
            "SELECT ?t ?c WHERE { \
               ?b a <https://ikigai-rs.dev/ns/cms#Book> ; \
                  <http://purl.org/dc/elements/1.1/title> ?t ; \
                  <http://purl.org/dc/elements/1.1/creator> ?c }",
        );
        assert!(
            json.contains("Rust in Action"),
            "book title in graph: {json}"
        );
        assert!(json.contains("McNamara"), "author in graph: {json}");
        // Found by title search and rendered with the author line (books have a lookup
        // dc:identifier, so they ride the same card path as bookmarks).
        let html = resolve_html(&kernel, "urn:cms:search", &[("q", "rust in action")]);
        assert!(
            html.contains("Rust in Action"),
            "book found by search: {html}"
        );
        assert!(
            html.contains("class='cms-author'"),
            "author rendered: {html}"
        );
        assert!(html.contains("McNamara"), "author name shown: {html}");
        // The lookup rides as a string literal (like a bookmark URL), so it lands in the
        // href — an empty href would reload the room and drop the session.
        assert!(
            html.contains("href='https://openlibrary.org/search"),
            "book title has a real lookup href, not empty: {html}"
        );
        // Its Zotero tag (Rust → slug `rust`) joins the shared tag axis, so the book
        // shows up under a tag view alongside any bookmarks.
        let tagview = view(&kernel, "rust", "catalog");
        assert!(
            tagview.contains("Rust in Action"),
            "book under its slug tag: {tagview}"
        );
    }

    #[test]
    fn without_a_library_the_graph_is_bookmarks_only() {
        let (_dir, kernel) = fixture_kernel(false);
        let json = select(
            &kernel,
            "SELECT (COUNT(?b) AS ?n) WHERE { ?b a <https://ikigai-rs.dev/ns/cms#Book> }",
        );
        assert!(json.contains("\"0\""), "no books without a library: {json}");
    }

    #[test]
    fn the_type_facet_indexes_and_browses_kinds() {
        let (_dir, kernel) = fixture_kernel(true);
        // Bookmarks are typed now too (books already were), so both kinds are explicit.
        let json = select(
            &kernel,
            "SELECT (COUNT(?s) AS ?n) WHERE { ?s a <https://ikigai-rs.dev/ns/cms#Bookmark> }",
        );
        assert!(!json.contains("\"0\""), "bookmarks are typed: {json}");
        // The type index lists both kinds, each linking to its type view.
        let idx = resolve_html(&kernel, "urn:cms:types", &[]);
        assert!(idx.contains("urn:cms:type:book"), "book chip: {idx}");
        assert!(
            idx.contains("urn:cms:type:bookmark"),
            "bookmark chip: {idx}"
        );
        // A type view renders cards of that kind — the book view shows authors.
        let books = resolve_html(&kernel, "urn:cms:type:book", &[]);
        assert!(
            books.contains("class=\"cms-facet-label\">Books<"),
            "type header is the capitalized plural label: {books}"
        );
        assert!(
            books.contains("Rust in Action"),
            "book in book view: {books}"
        );
        assert!(
            books.contains("class='cms-author'"),
            "book view shows authors: {books}"
        );
        let bookmarks = resolve_html(&kernel, "urn:cms:type:bookmark", &[]);
        assert!(
            bookmarks.contains("quicwg.org"),
            "bookmark in bookmark view: {bookmarks}"
        );
        // An unknown kind is rejected (no arbitrary cms:{X} class off a client string).
        let iri = Iri::parse("urn:cms:type:widget").unwrap();
        assert!(
            Resolver::issue(&kernel, Request::new(Verb::Source, iri)).is_err(),
            "unknown type rejected"
        );
    }

    #[test]
    fn a_tag_view_scopes_to_a_type() {
        let (_dir, kernel) = fixture_kernel(true);
        // The fixture book "Rust in Action" is tagged rust; no bookmark is.
        let in_books = resolve_html(&kernel, "urn:cms:view:rust", &[("type", "book")]);
        assert!(
            in_books.contains("Rust in Action"),
            "rust scoped to books shows the book: {in_books}"
        );
        let in_bookmarks = resolve_html(&kernel, "urn:cms:view:rust", &[("type", "bookmark")]);
        assert!(
            !in_bookmarks.contains("Rust in Action"),
            "rust scoped to bookmarks excludes the book: {in_bookmarks}"
        );
    }
}
