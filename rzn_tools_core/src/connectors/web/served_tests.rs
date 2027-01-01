//! The web connector against a local server. The server is also the source's proxy: requests for
//! `http://site.test/...` (a name that does not resolve) reach it only through the proxy, so a
//! direct request would fail, and the server sees each request's absolute URL.

use super::*;
use crate::item::{item_from_value, items_page_from_value};
use std::sync::Mutex as StdMutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Requests the server saw: method and absolute URL, plus `If-None-Match`.
type Seen = Arc<StdMutex<Vec<(String, Option<String>)>>>;

const PAGE_A: &str = r#"<html><head><title>A</title>
  <meta property="og:title" content="Page A"><meta property="og:site_name" content="Site">
  <meta property="article:published_time" content="2026-11-01T00:00:00Z">
  <link rel="canonical" href="http://site.test/a"></head>
  <body><nav>Home Pricing</nav><main><h1>Page A</h1><p>Alpha words.</p></main></body></html>"#;

/// A page with enough main text, and one link in it.
const NORMAL: &str = r#"<html><head><title>N</title><script src="/a.js"></script></head><body>
  <nav><a href="/">Home</a></nav><main><h1>The press</h1>
  <p>The new press runs all night and prints many sheets an hour. It was built in the old hall by
  the river, where the first one stood for forty years. Two people look after it, one by day and
  one by night, and both of them learned the trade on the machine that it replaced last spring.</p>
  <p>See <a href="/more">how the new press was carried into the hall in one piece</a>.</p>
  </main></body></html>"#;

/// The hash of [`NORMAL`], taken with the code of 20b07ec, before links counted.
const NORMAL_HASH: &str = "10e6fbd8aa77dc5f4ff72cf08d88139bdab2ef4a59caa5dc08752649e0dc73eb";

/// A page whose text is all inside links.
fn cards(hour: &str) -> String {
    let card = |n: usize| {
        format!(
            "<a href=\"/c/{n}\"><h2>Press {n}</h2><p>The new press runs all night and prints \
             {hour} thousand sheets an hour.</p></a>"
        )
    };
    let cards: String = (0..6).map(card).collect();
    format!("<html><head><script src=\"/a.js\"></script></head><body><main>{cards}</main></body></html>")
}

fn answer(path: &str, if_none_match: Option<&str>) -> (u16, &'static str, String) {
    match path {
        "/robots.txt" => (
            200,
            "\r\nContent-Type: text/plain",
            "User-agent: *\nDisallow: /\nSitemap: http://site.test/sitemap.xml\n".into(),
        ),
        "/sitemap.xml" => (
            200,
            "\r\nContent-Type: application/xml",
            "<urlset><url><loc>http://site.test/a?utm_source=x</loc></url>\
             <url><loc>http://site.test/a/</loc></url>\
             <url><loc>http://site.test/b</loc></url></urlset>"
                .into(),
        ),
        "/llms.txt" => (404, "", String::new()),
        "/a" if if_none_match == Some("\"a1\"") => (304, "\r\nETag: \"a1\"", String::new()),
        "/a" => (
            200,
            "\r\nContent-Type: text/html\r\nETag: \"a1\"",
            PAGE_A.into(),
        ),
        "/normal" => (200, "\r\nContent-Type: text/html", NORMAL.into()),
        "/cards" => (200, "\r\nContent-Type: text/html", cards("nine")),
        "/cards-edited" => (200, "\r\nContent-Type: text/html", cards("ten")),
        "/b" => (403, "", "denied".into()),
        "/members" => (
            302,
            "\r\nLocation: http://site.test/login?next=/members",
            String::new(),
        ),
        "/login" => (
            200,
            "\r\nContent-Type: text/html",
            "<html><body><form>Email and password</form></body></html>".into(),
        ),
        "/token" => (401, "", String::new()),
        "/wall" => (
            403,
            "\r\nContent-Type: text/html",
            "<title>Just a moment...</title>".into(),
        ),
        "/old" => (410, "", String::new()),
        "/busy" => (429, "\r\nRetry-After: 0", String::new()),
        "/broken" => (500, "", String::new()),
        _ => (404, "", String::new()),
    }
}

async fn serve(seen: Seen) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = head.lines().next().unwrap_or("").to_string();
                let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let inm = head
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("if-none-match: ")
                            .or_else(|| l.strip_prefix("If-None-Match: "))
                    })
                    .map(str::to_string);
                seen.lock().unwrap().push((target.clone(), inm.clone()));
                let path = url::Url::parse(&target)
                    .map(|u| u.path().to_string())
                    .unwrap_or(target);
                let (status, headers, body) = answer(&path, inm.as_deref());
                let reply = format!(
                    "HTTP/1.1 {status} X{headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    port
}

async fn connector(port: u16) -> WebConnector {
    let auth =
        AuthDetails::from_iter([("proxy_url".to_string(), format!("http://127.0.0.1:{port}"))]);
    let mut connector = WebConnector::new(auth).await.unwrap();
    connector.gap = Duration::ZERO;
    connector
}

async fn call(
    connector: &WebConnector,
    tool: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value, ConnectorError> {
    let result = connector
        .call_tool(CallToolRequestParam {
            name: tool.to_string().into(),
            arguments: args.as_object().cloned(),
        })
        .await?;
    Ok(result.structured_content.unwrap_or_default())
}

#[tokio::test]
async fn a_proxied_site_is_listed_and_fetched_only_through_its_proxy() {
    let seen: Seen = Default::default();
    let port = serve(seen.clone()).await;
    let web = connector(port).await;

    let listing = call(
        &web,
        "list_pages",
        json!({"site": "http://site.test/", "output_format": "item_v2"}),
    )
    .await
    .unwrap();
    let page = items_page_from_value(listing).unwrap();
    let keys: Vec<_> = page.items.iter().map(|i| i.key.as_str()).collect();
    // `?utm_source=x` and the trailing slash are the same page.
    assert_eq!(keys, vec!["http://site.test/a", "http://site.test/b"]);

    let item = item_from_value(
        call(
            &web,
            "scrape_url",
            json!({"item_ref": "http://site.test/a", "output_format": "item_v2"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let document = item.document.clone().unwrap();
    assert_eq!(item.title.as_deref(), Some("Page A"));
    assert_eq!(document.etag.as_deref(), Some("\"a1\""));
    assert!(
        document.content_base64.is_some(),
        "the bytes ride with the item"
    );

    // The next run carries the validators and the server answers 304.
    let again = item_from_value(
        call(
            &web,
            "scrape_url",
            json!({"item_ref": "http://site.test/a", "if_none_match": "\"a1\"", "output_format": "item_v2"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(again.document.unwrap().not_modified);

    // A 403 is a block, named as one, and it fails its own key.
    let failure = failure_of(&web, "/b").await;
    assert_eq!(failure.code.as_deref(), Some("http_403"));
    assert!(failure.message.unwrap().contains("blocked: HTTP 403"));

    let seen = seen.lock().unwrap().clone();
    assert!(!seen.is_empty());
    // Every request reached the proxy in absolute form: none went direct.
    assert!(
        seen.iter()
            .all(|(target, _)| target.starts_with("http://site.test/")),
        "{seen:?}"
    );
    assert!(seen
        .iter()
        .any(|(target, inm)| target.ends_with("/a") && inm.is_some()));
}

/// Why a page's get failed, as an index reads it.
async fn failure_of(web: &WebConnector, path: &str) -> crate::item::GetError {
    let url = format!("http://site.test{path}");
    let output = call(
        web,
        "scrape_url",
        json!({"item_ref": url, "output_format": "item_v2"}),
    )
    .await
    .unwrap();
    let mut answer = crate::item::get_answer_from_value(output).unwrap();
    assert!(answer.items.is_empty() && answer.gone.is_empty());
    answer.failed.remove(&url).expect("the page's own failure")
}

#[tokio::test]
async fn each_failed_page_says_why_and_none_is_permanent() {
    use crate::item::GetErrorClass::{RateLimited, Transient};
    let port = serve(Default::default()).await;
    let web = connector(port).await;
    for (path, class, code) in [
        ("/members", Transient, "login_required"),
        ("/token", Transient, "login_required"),
        ("/wall", Transient, "bot_check"),
        ("/missing", Transient, "gone"),
        ("/old", Transient, "gone"),
        ("/busy", RateLimited, "rate_limited"),
        ("/broken", Transient, "http_500"),
    ] {
        let failure = failure_of(&web, path).await;
        assert_eq!(failure.code.as_deref(), Some(code), "{path}");
        assert_eq!(failure.class, class, "{path}");
    }
    assert_eq!(failure_of(&web, "/busy").await.retry_after_s, Some(0));
    // A site that does not answer at all.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let down = connector(closed.local_addr().unwrap().port()).await;
    drop(closed);
    let failure = failure_of(&down, "/a").await;
    assert_eq!(failure.code.as_deref(), Some("unreachable"));
    assert_eq!(failure.class, Transient);
    // A text read still ends in an error that names the reason.
    let error = call(&web, "scrape_url", json!({"url": "http://site.test/wall"}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("blocked: HTTP 403"), "{error}");
}

/// Two reads of one host are at least the gap apart, however many callers ask at once.
#[tokio::test]
async fn one_host_is_asked_at_least_a_gap_apart() {
    let port = serve(Default::default()).await;
    let mut web = connector(port).await;
    web.gap = Duration::from_millis(300);
    let read = |path: &'static str| {
        let web = &web;
        async move {
            let url = format!("http://paced.test{path}");
            call(
                web,
                "scrape_url",
                json!({"item_ref": url, "output_format": "item_v2"}),
            )
            .await
            .unwrap();
        }
    };
    let started = std::time::Instant::now();
    tokio::join!(read("/a"), read("/missing"), read("/old"));
    assert!(started.elapsed() >= Duration::from_millis(600));
}

async fn hash_of(web: &WebConnector, path: &str) -> String {
    let url = format!("http://site.test{path}");
    let args = json!({"item_ref": url, "output_format": "item_v2"});
    let item = item_from_value(call(web, "scrape_url", args).await.unwrap()).unwrap();
    let document = item.document.unwrap();
    assert_eq!(document.shell, None, "{path}");
    assert_eq!(item.marker, document.sha256);
    document.sha256.unwrap()
}

/// The hash decides whether a stored page is read and embedded again, so a page that was always
/// read keeps the one it had before links counted.
#[tokio::test]
async fn a_normal_page_keeps_its_hash() {
    let port = serve(Default::default()).await;
    let web = connector(port).await;
    assert_eq!(hash_of(&web, "/normal").await, NORMAL_HASH);
}

#[tokio::test]
async fn an_edit_inside_a_link_changes_the_hash_of_a_page_read_by_its_links() {
    let port = serve(Default::default()).await;
    let web = connector(port).await;
    let first = hash_of(&web, "/cards").await;
    assert_eq!(hash_of(&web, "/cards").await, first);
    assert_ne!(hash_of(&web, "/cards-edited").await, first);
}
