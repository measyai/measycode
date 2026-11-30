//! web_search and web_fetch: DuckDuckGo for search, plain HTTP for pages.

use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;

const MAX_RESULTS: usize = 6;
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PAGE: usize = 64 << 10;
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

fn clean(s: &str) -> String {
    static TAG: OnceLock<Regex> = OnceLock::new();
    let s = re(&TAG, r"<[^>]*>").replace_all(s, "");
    let s = html_escape::decode_html_entities(&s);
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn real_url(raw: &str) -> String {
    let raw = raw.trim();
    let raw = if raw.starts_with("//") { format!("https:{raw}") } else { raw.to_string() };
    if let Ok(u) = reqwest::Url::parse(&raw) {
        if let Some((_, v)) = u.query_pairs().find(|(k, _)| k == "uddg") {
            return v.into_owned();
        }
    }
    html_escape::decode_html_entities(&raw).into_owned()
}

fn parse(html: &str, title: &Regex, snippet: &Regex) -> Vec<Hit> {
    let snippets: Vec<String> = snippet.captures_iter(html).map(|c| clean(&c[1])).collect();
    let mut hits = Vec::new();
    for (i, c) in title.captures_iter(html).enumerate() {
        let (url, t) = (real_url(&c[1]), clean(&c[2]));
        if !t.is_empty() && !url.is_empty() && !url.contains("duckduckgo.com/y.js") {
            hits.push(Hit { title: t, url, snippet: snippets.get(i).cloned().unwrap_or_default() });
        }
        if hits.len() >= MAX_RESULTS {
            break;
        }
    }
    hits
}

async fn ddg(endpoint: &str, query: &str, lite: bool) -> Result<Vec<Hit>, String> {
    static HT: OnceLock<Regex> = OnceLock::new();
    static HS: OnceLock<Regex> = OnceLock::new();
    static LT: OnceLock<Regex> = OnceLock::new();
    static LS: OnceLock<Regex> = OnceLock::new();
    let res = crate::api::client()
        .post(endpoint)
        .header("User-Agent", BROWSER_UA)
        .header("Accept-Language", "en-US,en;q=0.9")
        .form(&[("q", query)])
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status().as_u16()));
    }
    let html = res.text().await.map_err(|e| e.to_string())?;
    Ok(if lite {
        parse(
            &html,
            re(&LT, r#"(?s)<a[^>]+class="[^"]*result-link[^"]*"[^>]+href="([^"]+)"[^>]*>(.*?)</a>"#),
            re(&LS, r#"(?s)<td[^>]+class="[^"]*result-snippet[^"]*"[^>]*>(.*?)</td>"#),
        )
    } else {
        parse(
            &html,
            re(&HT, r#"(?s)<a[^>]+class="[^"]*result__a[^"]*"[^>]+href="([^"]+)"[^>]*>(.*?)</a>"#),
            re(&HS, r#"(?s)<(?:a|div)[^>]+class="[^"]*result__snippet[^"]*"[^>]*>(.*?)</(?:a|div)>"#),
        )
    })
}

pub async fn search(query: &str) -> Result<Vec<Hit>, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("web_search needs a query.".into());
    }
    let mut last = String::from("no results");
    for (endpoint, lite) in [("https://html.duckduckgo.com/html/", false), ("https://lite.duckduckgo.com/lite/", true)] {
        match ddg(endpoint, query, lite).await {
            Ok(hits) if !hits.is_empty() => return Ok(hits),
            Ok(_) => {}
            Err(e) => last = e,
        }
    }
    if last == "no results" {
        Ok(Vec::new())
    } else {
        Err(last)
    }
}

pub fn format_hits(query: &str, hits: &[Hit]) -> String {
    if hits.is_empty() {
        return format!("No search results for {query:?}.");
    }
    let mut out = format!("Search results for {query:?}:\n");
    for (i, h) in hits.iter().enumerate() {
        out.push_str(&format!("\n{}. {}\n   URL: {}\n", i + 1, h.title, h.url));
        if !h.snippet.is_empty() {
            out.push_str(&format!("   {}\n", h.snippet));
        }
    }
    out
}

pub fn page_text(html: &str) -> String {
    static DROP: OnceLock<Regex> = OnceLock::new();
    static BREAK: OnceLock<Regex> = OnceLock::new();
    let html = re(&DROP, r"(?si)<(script|style|head|nav|header|footer|svg|noscript)[^>]*>.*?</(script|style|head|nav|header|footer|svg|noscript)>").replace_all(html, "");
    let html = re(&BREAK, r"(?i)<(br|p|div|h[1-6]|li|tr|pre|section|article)[^>]*>").replace_all(&html, "\n");
    html.lines().map(clean).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
}

pub async fn fetch(url: &str) -> Result<String, String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("web_fetch needs a url.".into());
    }
    let url = if url.starts_with("http://") || url.starts_with("https://") { url.to_string() } else { format!("https://{url}") };
    let res = crate::api::client()
        .get(&url)
        .header("User-Agent", BROWSER_UA)
        .header("Accept", "text/html,text/plain,application/json;q=0.9,*/*;q=0.8")
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("fetch failed: {e}"))?;
    let status = res.status();
    if !status.is_success() {
        return Err(format!("fetch failed with HTTP {}", status.as_u16()));
    }
    let kind = res.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let mut body = Vec::new();
    let mut stream = res.bytes_stream();
    use futures_util::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        body.extend_from_slice(&chunk);
        if body.len() > 1 << 20 {
            break;
        }
    }
    let raw = String::from_utf8_lossy(&body);
    let text = if kind.contains("json") || kind.contains("text/plain") || kind.contains("markdown") { raw.into_owned() } else { page_text(&raw) };
    Ok(crate::tools::clip(text, MAX_PAGE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_text() {
        let t = page_text("<html><head><title>x</title></head><body><nav>menu</nav><p>Hello &amp; <b>world</b></p><script>x()</script></body></html>");
        assert_eq!(t, "Hello & world");
    }

    #[test]
    fn unwraps_redirects() {
        assert_eq!(real_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio&rut=1"), "https://docs.rs/tokio");
    }
}
