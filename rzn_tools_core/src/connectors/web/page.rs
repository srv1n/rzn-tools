//! What a fetched page says about itself (source-network design 3.3, 3.6 and 3.7): its fields from
//! Open Graph, then JSON-LD, then plain HTML tags, in that order of trust; its canonical URL; and
//! whether the bytes are the page at all or a bot wall or an empty JavaScript shell.

use scraper::{ElementRef, Html, Selector};
use serde_json::Value;

/// A page's own fields. Each is the first one found in Open Graph, JSON-LD, then HTML.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct PageFields {
    pub title: Option<String>,
    pub description: Option<String>,
    pub site_name: Option<String>,
    pub author: Option<String>,
    pub published: Option<String>,
    pub modified: Option<String>,
    pub image: Option<String>,
    pub keywords: Vec<String>,
    /// `rel=canonical`, resolved against the page URL.
    pub canonical: Option<String>,
}

fn select<'a>(html: &'a Html, css: &str) -> Vec<ElementRef<'a>> {
    match Selector::parse(css) {
        Ok(selector) => html.select(&selector).collect(),
        Err(_) => Vec::new(),
    }
}

fn clean(value: &str) -> Option<String> {
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    (!value.is_empty()).then_some(value)
}

fn meta(html: &Html, attr: &str, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        select(html, &format!("meta[{attr}=\"{name}\"]"))
            .into_iter()
            .find_map(|el| el.value().attr("content").and_then(clean))
    })
}

fn first<const N: usize>(choices: [Option<String>; N]) -> Option<String> {
    choices.into_iter().flatten().next()
}

/// JSON-LD types read for page fields.
const LD_TYPES: &[&str] = &[
    "Article",
    "NewsArticle",
    "BlogPosting",
    "TechArticle",
    "Report",
    "WebPage",
    "AboutPage",
    "FAQPage",
    "Product",
    "Organization",
    "Corporation",
    "WebSite",
    "SoftwareApplication",
    "BreadcrumbList",
];

/// Fields from the page's JSON-LD blocks; the first typed object that has a field wins it.
#[derive(Default)]
struct LdFields {
    title: Option<String>,
    description: Option<String>,
    site_name: Option<String>,
    author: Option<String>,
    published: Option<String>,
    modified: Option<String>,
    image: Option<String>,
}

fn ld_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => clean(text),
        Value::Object(object) => object
            .get("name")
            .or_else(|| object.get("url"))
            .and_then(ld_text),
        Value::Array(values) => values.iter().find_map(ld_text),
        _ => None,
    }
}

fn ld_types(object: &serde_json::Map<String, Value>) -> Vec<String> {
    match object.get("@type") {
        Some(Value::String(kind)) => vec![kind.clone()],
        Some(Value::Array(kinds)) => kinds
            .iter()
            .filter_map(|k| k.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

fn ld_objects(value: &Value, out: &mut Vec<serde_json::Map<String, Value>>) {
    match value {
        Value::Array(values) => values.iter().for_each(|v| ld_objects(v, out)),
        Value::Object(object) => {
            if let Some(graph) = object.get("@graph") {
                ld_objects(graph, out);
            }
            out.push(object.clone());
        }
        _ => {}
    }
}

fn read_ld(html: &Html) -> LdFields {
    let mut objects = Vec::new();
    for script in select(html, "script[type=\"application/ld+json\"]") {
        let text = script.text().collect::<String>();
        if let Ok(value) = serde_json::from_str::<Value>(text.trim()) {
            ld_objects(&value, &mut objects);
        }
    }
    let mut out = LdFields::default();
    for object in &objects {
        let types = ld_types(object);
        if !types.iter().any(|t| LD_TYPES.contains(&t.as_str())) {
            continue;
        }
        let site = types
            .iter()
            .any(|t| matches!(t.as_str(), "Organization" | "Corporation" | "WebSite"));
        let get = |name: &str| object.get(name).and_then(ld_text);
        if site {
            out.site_name = out.site_name.take().or_else(|| get("name"));
            continue;
        }
        out.title = out
            .title
            .take()
            .or_else(|| get("headline"))
            .or_else(|| get("name"));
        out.description = out.description.take().or_else(|| get("description"));
        out.author = out.author.take().or_else(|| get("author"));
        out.published = out.published.take().or_else(|| get("datePublished"));
        out.modified = out.modified.take().or_else(|| get("dateModified"));
        out.image = out.image.take().or_else(|| get("image"));
        out.site_name = out.site_name.take().or_else(|| get("publisher"));
    }
    out
}

fn resolve(base: &url::Url, href: &str) -> Option<String> {
    base.join(href.trim()).ok().map(|url| url.to_string())
}

/// The page's fields and canonical URL. `base` is the URL the page was fetched from.
pub(super) fn read_fields(html: &Html, base: &url::Url) -> PageFields {
    let ld = read_ld(html);
    let title_tag = select(html, "title")
        .into_iter()
        .find_map(|el| clean(&el.text().collect::<String>()));
    let heading = select(html, "h1")
        .into_iter()
        .find_map(|el| clean(&el.text().collect::<String>()));
    let og = |names: &[&str]| meta(html, "property", names);
    let named = |names: &[&str]| meta(html, "name", names);
    // An `article:author` is often a profile URL, which is no name.
    let og_author = og(&["article:author", "og:article:author"]).filter(|a| !a.starts_with("http"));
    let ld_author = ld.author.filter(|a| !a.starts_with("http"));
    PageFields {
        title: first([og(&["og:title"]), ld.title, title_tag, heading]),
        description: first([
            og(&["og:description"]),
            ld.description,
            named(&["description"]),
        ]),
        site_name: first([
            og(&["og:site_name"]),
            ld.site_name,
            named(&["application-name"]),
        ]),
        author: first([og_author, ld_author, named(&["author"])]),
        published: first([
            og(&["article:published_time", "og:published_time"]),
            ld.published,
            named(&["date", "publish-date", "pubdate"]),
        ]),
        modified: first([
            og(&["article:modified_time", "og:updated_time"]),
            ld.modified,
            named(&["last-modified"]),
        ]),
        image: first([
            og(&["og:image", "og:image:url"]),
            ld.image,
            named(&["twitter:image"]),
        ])
        .and_then(|src| resolve(base, &src)),
        keywords: named(&["keywords"])
            .map(|k| k.split(',').filter_map(clean).collect::<Vec<_>>())
            .unwrap_or_default(),
        canonical: select(html, "link[rel=\"canonical\"]")
            .into_iter()
            .find_map(|el| el.value().attr("href"))
            .and_then(|href| resolve(base, href)),
    }
}

/// Words in a text.
pub(super) fn words(text: &str) -> usize {
    text.split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .count()
}

/// The fewest words of main text a page must have unless it shows no sign of rendering in a
/// browser (design 3.7).
pub(super) const SHELL_WORDS: usize = 50;

/// Element ids an app mounts into.
const MOUNTS: &[&str] = &[
    "#root",
    "#app",
    "#__next",
    "#__nuxt",
    "#___gatsby",
    "#svelte",
    "app-root",
];

const JS_NOTICES: &[&str] = &[
    "enable javascript",
    "javascript is required",
    "javascript is disabled",
    "requires javascript",
    "turn on javascript",
    "you need to enable javascript",
];

/// The fewest words a link must have to count as text of the page: a card whose whole text is the
/// link does, a menu entry or a "Read more" does not.
const LINK_WORDS: usize = 8;

/// Words in an element's id or class that mark page furniture rather than its content.
const FURNITURE_MARKS: &[&str] = &[
    "cookie",
    "consent",
    "gdpr",
    "sidebar",
    "side-bar",
    "breadcrumb",
    "skip-link",
    "skip-to",
    "footer",
];

/// Elements that run on within a line: their edges end no word.
const INLINE: &[&str] = &[
    "a", "abbr", "b", "bdi", "bdo", "cite", "code", "data", "del", "dfn", "em", "font", "i", "ins",
    "kbd", "label", "mark", "q", "s", "samp", "small", "span", "strong", "sub", "sup", "time", "u",
    "var", "wbr",
];

/// Whether an element holds an element named one of `names`.
fn holds(element: ElementRef<'_>, names: &[&str]) -> bool {
    element
        .descendants()
        .skip(1)
        .filter_map(ElementRef::wrap)
        .any(|inner| names.contains(&inner.value().name()))
}

/// Whether the index's reader leaves an element out of a page's text. The same rule as
/// `is_furniture` and `is_hidden_element` in the backend's `rzn-extract` (`processors/html.rs`):
/// text it would not store must not make a page count as read.
fn left_out(element: ElementRef<'_>) -> bool {
    let value = element.value();
    let in_content = || {
        element
            .ancestors()
            .filter_map(ElementRef::wrap)
            .any(|parent| matches!(parent.value().name(), "article" | "main"))
    };
    match value.name() {
        "head" | "script" | "style" | "noscript" | "template" | "nav" | "aside" | "dialog" => {
            return true
        }
        "footer" => return !in_content(),
        // A page header that holds the title and no navigation is the post's own header.
        "header" => {
            return !in_content() && (holds(element, &["nav"]) || !holds(element, &["h1", "h2"]))
        }
        _ => {}
    }
    if value.attr("aria-hidden") == Some("true") {
        return true;
    }
    match value.attr("role") {
        Some("navigation" | "complementary" | "search" | "dialog" | "alertdialog") => return true,
        Some("banner" | "contentinfo") => return !in_content(),
        _ => {}
    }
    // A mark on a wrapper of the content (`body.has-sidebar`) says nothing about the wrapper.
    if matches!(value.name(), "html" | "body" | "main" | "article") {
        return false;
    }
    let marked = value.id().into_iter().chain(value.classes()).any(|mark| {
        let mark = mark.to_ascii_lowercase();
        FURNITURE_MARKS.iter().any(|word| mark.contains(word))
    });
    marked && !holds(element, &["main", "article", "h1"])
}

/// An element's text with whitespace collapsed. Inline elements join their pieces as a browser
/// shows them (`<span>H</span><span>e</span>` is one word); any other element ends a word.
fn joined_text(element: ElementRef<'_>) -> String {
    let mut text = String::new();
    // `None` is the edge of an element that ends a word.
    let mut open = vec![Some(*element)];
    while let Some(next) = open.pop() {
        let Some(node) = next else {
            text.push(' ');
            continue;
        };
        if let Some(piece) = node.value().as_text() {
            text.push_str(piece);
        } else if let Some(inner) = ElementRef::wrap(node) {
            if left_out(inner) {
                continue;
            }
            let ends_word = !INLINE.contains(&inner.value().name());
            open.extend(ends_word.then_some(None));
            open.extend(node.children().rev().map(Some));
            open.extend(ends_word.then_some(None));
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text of each link in the page's content, in page order.
fn content_links(html: &Html) -> Vec<String> {
    let mut links = Vec::new();
    let mut open: Vec<_> = select(html, "body").into_iter().map(|body| *body).collect();
    while let Some(node) = open.pop() {
        let Some(element) = ElementRef::wrap(node) else {
            continue;
        };
        if left_out(element) {
            continue;
        }
        if element.value().name() == "a" {
            links.push(joined_text(element));
        } else {
            open.extend(node.children().rev());
        }
    }
    links
}

/// What a fetched page's bytes are.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Its main text is the page.
    Page,
    /// The main text alone looks like a shell, but the page's sentences are inside links. Holds
    /// the links' text, which the main text leaves out: the change hash needs it.
    LinkPage(String),
    /// An empty shell, and why.
    Shell(String),
}

/// Whether a fetched page is its main text, its links or an empty shell. Links count only towards
/// [`SHELL_WORDS`]: one consent or sign-in link does not make a page of a script-only one.
pub(super) fn verdict(html: &Html, main_words: usize) -> Verdict {
    let Some(shell) = empty_shell(html, main_words) else {
        return Verdict::Page;
    };
    let links = content_links(html);
    let sentences: usize = links
        .iter()
        .map(|link| words(link))
        .filter(|count| *count >= LINK_WORDS)
        .sum();
    if main_words + sentences >= SHELL_WORDS {
        Verdict::LinkPage(links.join("\n"))
    } else {
        Verdict::Shell(shell)
    }
}

/// Why a fetched page is an empty shell, or `None` when its main text is the page.
///
/// A page is a shell when its main text is under [`SHELL_WORDS`] words and it shows a sign it is
/// rendered by script: an empty app mount, an enable-JavaScript notice, or almost no text beside a
/// script. A short static page (a contact page, a stub) is not a shell.
fn empty_shell(html: &Html, main_words: usize) -> Option<String> {
    if main_words >= SHELL_WORDS {
        return None;
    }
    let body_text = select(html, "body")
        .into_iter()
        .map(|el| el.text().collect::<String>().to_lowercase())
        .collect::<String>();
    if let Some(notice) = JS_NOTICES.iter().find(|notice| body_text.contains(*notice)) {
        return Some(format!(
            "empty_shell: {main_words} words and a \"{notice}\" notice"
        ));
    }
    for mount in MOUNTS {
        if let Some(el) = select(html, mount).into_iter().next() {
            if words(&el.text().collect::<String>()) < 5 {
                return Some(format!(
                    "empty_shell: {main_words} words and an empty {mount} mount"
                ));
            }
        }
    }
    let scripted = !select(html, "script[src], script[type=\"module\"]").is_empty();
    if scripted && main_words < 10 {
        return Some(format!("empty_shell: {main_words} words beside scripts"));
    }
    None
}

/// Text that only a bot wall or challenge page shows.
const WALLS: &[&str] = &[
    "just a moment...",
    "attention required! | cloudflare",
    "checking your browser before accessing",
    "cf-browser-verification",
    "/cdn-cgi/challenge-platform",
    "px-captcha",
    "verify you are a human",
    "are you a robot",
    "sign in to confirm you",
    "unusual traffic from your computer",
    "<title>human verification</title>",
    "awswafcookiedomainlist",
];

/// Why an answer to `url` is not the page, or `None` when it is. No failure is `permanent`: a
/// wall comes down, a page comes back, and only its list says that it is no longer wanted.
pub(super) fn failure(
    url: &str,
    fetched: &crate::source_http::pace::Fetched,
    body: &str,
) -> Option<crate::item::GetError> {
    use crate::item::GetErrorClass::{RateLimited, Transient};
    use reqwest::StatusCode;
    let status = fetched.status;
    let blocked = blocked(status, body);
    let (class, code) = match status {
        StatusCode::TOO_MANY_REQUESTS => (RateLimited, "rate_limited".to_string()),
        StatusCode::UNAUTHORIZED => (Transient, "login_required".to_string()),
        StatusCode::NOT_FOUND | StatusCode::GONE => (Transient, "gone".to_string()),
        _ if walled(body) && blocked.is_some() => (Transient, "bot_check".to_string()),
        s if !s.is_success() => (Transient, format!("http_{}", s.as_u16())),
        _ if sent_to_sign_in(url, &fetched.final_url) => (Transient, "login_required".to_string()),
        _ => return None,
    };
    let reason = match (&blocked, status.is_success()) {
        (Some(reason), _) => reason.clone(),
        (None, true) => "blocked: sign-in page".to_string(),
        (None, false) => format!("HTTP {}", status.as_u16()),
    };
    Some(crate::item::GetError {
        class,
        retry_after_s: fetched.retry_after,
        code: Some(code),
        message: Some(format!("{reason} from {url}")),
    })
}

fn walled(body: &str) -> bool {
    let lower = body.to_lowercase();
    WALLS.iter().any(|marker| lower.contains(marker))
}

/// Whether a request for a page was answered by a redirect to a sign-in page.
fn sent_to_sign_in(url: &str, final_url: &str) -> bool {
    const SIGN_IN: &[&str] = &["login", "log-in", "signin", "sign-in", "sign_in", "sso"];
    let names_sign_in = |url: &str| {
        url::Url::parse(url).is_ok_and(|url| {
            url.path_segments().is_some_and(|mut parts| {
                parts.any(|part| {
                    let part = part.to_ascii_lowercase();
                    let part = part.split('.').next().unwrap_or_default();
                    SIGN_IN.contains(&part)
                })
            })
        })
    };
    names_sign_in(final_url) && !names_sign_in(url)
}

/// Why a fetched answer is a block rather than the page, or `None`.
pub(super) fn blocked(status: reqwest::StatusCode, body: &str) -> Option<String> {
    use reqwest::StatusCode;
    let lower = body.to_lowercase();
    let wall = WALLS.iter().find(|marker| lower.contains(*marker));
    match status {
        StatusCode::FORBIDDEN => Some("blocked: HTTP 403".to_string()),
        StatusCode::TOO_MANY_REQUESTS => Some("blocked: HTTP 429 after back-off".to_string()),
        s if (s.is_client_error() || s.is_server_error()) && wall.is_some() => {
            Some(format!("blocked: HTTP {} bot wall", s.as_u16()))
        }
        s if s.is_success() => wall
            .filter(|_| words(&lower) < 400)
            .map(|marker| format!("blocked: bot wall ({marker})")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> url::Url {
        url::Url::parse("https://example.com/post/1").unwrap()
    }

    #[test]
    fn open_graph_wins_over_json_ld_which_wins_over_html() {
        let html = Html::parse_document(
            r#"<html><head>
            <title>Tag title</title>
            <meta name="description" content="Tag description">
            <meta name="author" content="Tag Author">
            <meta property="og:title" content="OG title">
            <meta property="og:image" content="/img/a.png">
            <link rel="canonical" href="/post/1?">
            <script type="application/ld+json">{"@context":"https://schema.org","@graph":[
              {"@type":"Organization","name":"Example Inc"},
              {"@type":"BlogPosting","headline":"LD title","description":"LD description",
               "author":{"@type":"Person","name":"LD Author"},
               "datePublished":"2026-01-02","dateModified":"2026-02-03"}]}</script>
            </head><body><h1>Heading</h1></body></html>"#,
        );
        let fields = read_fields(&html, &base());
        assert_eq!(fields.title.as_deref(), Some("OG title"));
        assert_eq!(fields.description.as_deref(), Some("LD description"));
        assert_eq!(fields.author.as_deref(), Some("LD Author"));
        assert_eq!(fields.site_name.as_deref(), Some("Example Inc"));
        assert_eq!(fields.published.as_deref(), Some("2026-01-02"));
        assert_eq!(fields.modified.as_deref(), Some("2026-02-03"));
        assert_eq!(
            fields.image.as_deref(),
            Some("https://example.com/img/a.png")
        );
        assert_eq!(
            fields.canonical.as_deref(),
            Some("https://example.com/post/1?")
        );
    }

    #[test]
    fn plain_tags_fill_what_nothing_richer_gives() {
        let html = Html::parse_document(
            r#"<html><head><title> Plain   title </title>
            <meta name="description" content="Plain description">
            <meta name="author" content="Plain Author">
            <meta name="keywords" content="a, b ,, c"></head><body></body></html>"#,
        );
        let fields = read_fields(&html, &base());
        assert_eq!(fields.title.as_deref(), Some("Plain title"));
        assert_eq!(fields.description.as_deref(), Some("Plain description"));
        assert_eq!(fields.author.as_deref(), Some("Plain Author"));
        assert_eq!(fields.keywords, vec!["a", "b", "c"]);
        assert_eq!(fields.site_name, None);
    }

    #[test]
    fn an_empty_app_mount_is_a_shell_and_a_short_static_page_is_not() {
        let shell = Html::parse_document(
            r#"<html><head><script type="module" src="/assets/index.js"></script></head>
            <body><div id="root"></div></body></html>"#,
        );
        assert!(empty_shell(&shell, 0).unwrap().contains("#root"));
        let notice = Html::parse_document(
            r#"<html><body><noscript>You need to enable JavaScript to run this app.</noscript>
            <div id="app"></div></body></html>"#,
        );
        assert!(empty_shell(&notice, 8)
            .unwrap()
            .contains("enable javascript"));
        let short = Html::parse_document(
            r#"<html><head><script src="/analytics.js"></script></head><body><main>
            <h1>Contact</h1><p>Write to us at hello at example dot com, or call during office
            hours on weekdays. We answer within two days.</p></main></body></html>"#,
        );
        assert_eq!(empty_shell(&short, 21), None);
        let long_app = Html::parse_document(r#"<html><body><div id="root"></div></body></html>"#);
        assert_eq!(empty_shell(&long_app, 300), None);
    }

    /// The verdict as `fetch_page` reaches it: the main text leaves the links out.
    fn judge(body: &str) -> Verdict {
        let html = Html::parse_document(&format!(
            r#"<html><head><script src="/app.js"></script></head><body>{body}</body></html>"#
        ));
        verdict(&html, words(&super::super::page_text(&html)))
    }

    fn is_shell(body: &str) -> bool {
        matches!(judge(body), Verdict::Shell(_))
    }

    /// `count` different words.
    fn prose(count: usize) -> String {
        let words: Vec<_> = (0..count).map(|n| format!("word{n}")).collect();
        words.join(" ")
    }

    fn link(count: usize) -> String {
        format!(r#"<a href="/x">{}</a>"#, prose(count))
    }

    #[test]
    fn a_page_of_short_links_is_a_shell() {
        assert!(is_shell(&format!("<main>{}</main>", link(3).repeat(60))));
        // A headline that only leads to another site.
        assert!(is_shell(
            r#"<main><h1>We won a prize</h1><a href="https://example.org/a">Read more</a></main>"#
        ));
    }

    #[test]
    fn one_consent_or_sign_in_link_on_a_script_only_page_is_a_shell() {
        assert!(is_shell(&link(10)));
        assert!(is_shell(&format!(r#"<div id="root"></div>{}"#, link(10))));
    }

    #[test]
    fn a_link_counts_from_8_words_and_a_page_from_50() {
        assert!(is_shell(&link(7).repeat(20)));
        assert!(!is_shell(&link(8).repeat(7)));
        assert!(is_shell(&format!("{}{}", link(40), link(9))));
        assert!(!is_shell(&format!("{}{}", link(40), link(10))));
        // The main text counts with them.
        assert!(is_shell(&format!("<p>{}</p>{}", prose(5), link(44))));
        assert!(!is_shell(&format!("<p>{}</p>{}", prose(5), link(45))));
    }

    #[test]
    fn links_the_index_leaves_out_never_count() {
        let links = link(20).repeat(5);
        for wrapper in [
            "nav",
            "header",
            "footer",
            "aside",
            "dialog",
            "noscript",
            "template",
            r#"div role="navigation""#,
            r#"div role="dialog""#,
            r#"div aria-hidden="true""#,
            r#"div class="CookieBar""#,
            r#"div id="consent-box""#,
            r#"div class="left-sidebar""#,
            r#"div class="site-footer""#,
            r#"ol class="breadcrumbs""#,
        ] {
            let name = wrapper.split(' ').next().unwrap();
            let body = format!("<{wrapper}><div>{links}</div></{name}>");
            let html = Html::parse_document(&format!("<body>{body}</body>"));
            assert_eq!(content_links(&html), [""; 0], "{wrapper}");
        }
        for inner in ["script", "style", "noscript", "template"] {
            let body = format!(r#"<a href="/x"><{inner}>{}</{inner}>Open</a>"#, prose(80));
            let html = Html::parse_document(&format!("<body>{body}</body>"));
            assert_eq!(content_links(&html), ["Open"], "{inner}");
        }
        assert!(is_shell(&format!("<nav><div>{links}</div></nav>")));
        // A mark on a wrapper that holds the content is not furniture.
        assert!(!is_shell(&format!(
            r#"<div class="has-sidebar"><main>{links}</main></div>"#
        )));
    }

    #[test]
    fn pieces_of_one_word_are_one_word() {
        let html = Html::parse_document(
            r#"<body><a href="/x"><h2><span>H</span><span>e</span>llo</h2><p>big
            <b>wor</b>ld<br>again</p></a></body>"#,
        );
        assert_eq!(content_links(&html), ["Hello big world again"]);
        let spelled: String = prose(4)
            .chars()
            .map(|c| format!("<span>{c}</span>"))
            .collect();
        assert!(is_shell(
            &format!(r#"<a href="/x">{spelled}</a>"#).repeat(20)
        ));
    }

    /// The shapes of two real pages that were taken for empty: a few long cards and several short
    /// links under a four-word heading; and a long list of linked summaries under a two-word one.
    #[test]
    fn pages_whose_sentences_are_inside_links_are_pages() {
        let cards: String = [125, 104, 29, 20, 3, 3].map(link).concat();
        let few = format!("<main><h1>{}</h1>{cards}</main>", prose(4));
        let many = format!("<main><h1>{}</h1>{}</main>", prose(2), link(15).repeat(41));
        for body in [few, many] {
            let Verdict::LinkPage(text) = judge(&body) else {
                panic!("not read by its links")
            };
            assert!(words(&text) > 250);
        }
    }

    #[test]
    fn a_normal_page_with_links_is_judged_by_its_main_text() {
        let text = format!("<p>{} {}</p>", prose(60), link(20));
        assert_eq!(judge(&format!("<main>{text}</main>")), Verdict::Page);
    }

    #[test]
    fn a_403_a_429_and_a_challenge_page_are_blocks_and_a_page_is_not() {
        use reqwest::StatusCode;
        assert!(blocked(StatusCode::FORBIDDEN, "").is_some());
        assert!(blocked(StatusCode::TOO_MANY_REQUESTS, "").is_some());
        let wall = "<html><title>Just a moment...</title><body>Checking</body></html>";
        assert!(blocked(StatusCode::OK, wall).unwrap().contains("bot wall"));
        assert!(blocked(StatusCode::SERVICE_UNAVAILABLE, wall).is_some());
        // An AWS WAF challenge answers 405 with a verification page.
        let waf = "<html><head><title>Human Verification</title><script>window.awsWafCookieDomainList = [];</script>";
        assert!(blocked(StatusCode::METHOD_NOT_ALLOWED, waf).is_some());
        assert_eq!(
            blocked(StatusCode::OK, "<html><body>Hello</body></html>"),
            None
        );
        assert_eq!(blocked(StatusCode::NOT_FOUND, "missing"), None);
    }
}
