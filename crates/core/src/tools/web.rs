//! Bounded web tools: page markup must not consume the model's context window.
use crate::config::web_fetch::{
    WebFetchReaderConfig, WebFetchSettings, DEFAULT_FIRECRAWL_BASE, DEFAULT_JINA_BASE,
};
use crate::native_engine::tool_loop::EngineEvent;
use anyhow::{anyhow, bail, Result};
use futures::{stream::FuturesUnordered, StreamExt};
use scraper::{ElementRef, Html, Selector};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::PathBuf,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_PDF_RESPONSE_BYTES: usize = 20 * 1024 * 1024;
const DEFAULT_CHARS: usize = 12_000;
const MAX_CHARS: usize = 50_000;
const PDF_AUTO_PAGE_LIMIT: usize = 10;
const FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
const JINA_TIMEOUT: Duration = Duration::from_secs(30);
/// Reader fallback for pages whose text is hidden behind client-side rendering.
const JINA_READER_BASE: &str = DEFAULT_JINA_BASE;
const MAX_REDIRECTS: usize = 10;
const THIN_HTML_CHARS: u64 = 200;
const THIN_HTML_MIN_BYTES: usize = 1024;
const USER_AGENT: &str = concat!(
    "Mozilla/5.0 (compatible; DeepSeekCode/",
    env!("CARGO_PKG_VERSION"),
    "; WebReader)"
);
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub(crate) fn http_url(url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("Only HTTP(S) URLs are supported");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("WebFetch refuses URLs containing credentials");
    }
    Ok(parsed)
}

/// Ordinary execution only sends HTTPS. Local plaintext needs a separate grant.
pub(super) fn model_url(url: &str, local_approved: bool) -> Result<String> {
    let mut parsed = http_url(url)?;
    let local = crate::permissions::web_fetch::requires_local_approval(url);
    if local && !local_approved {
        bail!("WebFetch requires approval to access this local or private address");
    }
    if parsed.scheme() == "http" && local {
        bail!("WebFetch requires plaintext HTTP approval for this address");
    }
    if parsed.scheme() == "http" {
        if sensitive_query(&parsed) {
            bail!("WebFetch refuses credential parameters in HTTP URLs");
        }
        parsed
            .set_scheme("https")
            .map_err(|_| anyhow!("Cannot upgrade {url} to HTTPS"))?;
    }
    Ok(parsed.to_string())
}

#[derive(Debug, thiserror::Error)]
#[error("HTTPS upgrade failed ({0}); plaintext HTTP requires user approval")]
pub(crate) struct HttpFallbackRequired(&'static str);

fn upgrade_failure(error: &anyhow::Error, url: &reqwest::Url) -> Option<HttpFallbackRequired> {
    let request = error.downcast_ref::<reqwest::Error>()?;
    if request.url() != Some(url) || !request.is_connect() {
        return None;
    }
    // Return only a category; the cause chain may include the full request URL.
    let reason = if request.is_timeout() {
        "connection timeout"
    } else if error
        .chain()
        .skip(1)
        .any(|e| e.to_string().to_ascii_lowercase().contains("certificate"))
    {
        "TLS certificate validation"
    } else {
        "connection or TLS handshake"
    };
    Some(HttpFallbackRequired(reason))
}

fn sensitive_query(url: &reqwest::Url) -> bool {
    url.query_pairs().any(|(name, _)| {
        let key = name.to_ascii_lowercase().replace('-', "_");
        matches!(
            key.as_str(),
            "key"
                | "apikey"
                | "api_key"
                | "authorization"
                | "auth"
                | "password"
                | "passwd"
                | "signature"
                | "sig"
                | "session"
                | "sessionid"
                | "cookie"
        ) || key.contains("token")
            || key.contains("secret")
            || key.ends_with("_signature")
            || key.ends_with("_credential")
    })
}

pub(crate) fn validate_plaintext_http_input(input: &Value) -> Result<()> {
    plaintext_url(input).map(|_| ())
}

fn plaintext_url(input: &Value) -> Result<reqwest::Url> {
    let url = http_url(
        input["url"]
            .as_str()
            .ok_or_else(|| anyhow!("url required"))?,
    )?;
    if url.scheme() != "http" || !is_cacheable(input) || sensitive_query(&url) {
        bail!("Plaintext HTTP requires an HTTP URL without credentials or custom headers");
    }
    Ok(url)
}

/// Scope comes from the engine, not the tool JSON. Plaintext pages never enter the shared cache or reader.
pub(crate) async fn execute_approved_http_fetch_async(
    input: Value,
    proxy: Option<&str>,
    approved_scope: &str,
    exact_request: bool,
) -> Result<Value> {
    let url = plaintext_url(&input)?;
    let origin = url.origin().ascii_serialization();
    if approved_scope != if exact_request { url.as_str() } else { &origin } {
        bail!("Plaintext HTTP request outside the approved scope");
    }
    let local = crate::permissions::web_fetch::requires_local_approval(url.as_str());
    let client = async_client(proxy, local, Some((origin, exact_request)))?;
    let page = direct_page_async(&client, &url, &input)
        .await
        .map_err(|_| anyhow!("Approved plaintext HTTP request failed or redirect refused"))?;
    let mut result = render_page(page, input, None).await?;
    result["transport"] = json!("plaintext_http");
    result["warning"] = json!("Fetched over unencrypted HTTP.");
    Ok(result)
}

const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const CACHE_ENTRIES: usize = 32;

/// Final URL, content type, body and whether the body was cut at the limit.
#[derive(Clone)]
struct Page {
    final_url: String,
    content_type: String,
    bytes: Vec<u8>,
    truncated: bool,
    /// Set when the text came from the Jina Reader fallback.
    via: Option<&'static str>,
}

impl Page {
    fn render(&self, input: &Value) -> Result<Value> {
        let mut result = page_result(
            input,
            &self.final_url,
            &self.content_type,
            &self.bytes,
            self.truncated,
        )?;
        if let Some(via) = self.via {
            result["via"] = Value::String(via.to_owned());
        }
        Ok(result)
    }
}

async fn render_page(
    page: Page,
    input: Value,
    event_tx: Option<mpsc::Sender<EngineEvent>>,
) -> Result<Value> {
    let raw = input["raw"].as_bool().unwrap_or(false);
    let mime = bare_mime(&page.content_type);
    if !raw && is_pdf_content(&mime, &page.bytes) {
        return render_pdf_page_async(page, input, event_tx).await;
    }
    // Parsing a large document is CPU work; keep it off the async executor.
    tokio::task::spawn_blocking(move || page.render(&input)).await?
}

/// Downloads are reused for 15 minutes per URL, as in the reference CLI.
static CACHE: LazyLock<Mutex<HashMap<String, (Instant, Page)>>> = LazyLock::new(Default::default);

fn cached(url: &str) -> Option<Page> {
    let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .get(url)
        .filter(|(at, _)| at.elapsed() < CACHE_TTL)
        .map(|(_, page)| page.clone())
}

fn remember(url: &str, page: &Page) {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
    if cache.len() >= CACHE_ENTRIES {
        if let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
        }
    }
    cache.insert(url.to_owned(), (Instant::now(), page.clone()));
}

/// Redirects up to ten hops are followed, including cross-host ones. A local
/// or private target is refused unless the original URL was itself local, so a
/// public page cannot bounce the request onto the internal network.
fn redirect_policy(
    allow_local_target: bool,
    plaintext: Option<(String, bool)>,
) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        if !matches!(attempt.url().scheme(), "http" | "https") {
            return attempt.error("Redirect to unsupported URL scheme");
        }
        if !allow_local_target
            && crate::permissions::web_fetch::requires_local_approval(attempt.url().as_str())
        {
            return attempt.error(
                "WebFetch refuses to follow a redirect from a public address to a local or private address",
            );
        }
        let target = attempt.url();
        if !target.username().is_empty() || target.password().is_some() {
            return attempt.error("Redirect contains credentials");
        }
        if let Some((origin, exact)) = &plaintext {
            if *exact || target.origin().ascii_serialization() != *origin || sensitive_query(target)
            {
                return attempt
                    .error("Redirect outside the plaintext HTTP grant or contains credentials");
            }
        } else if attempt.previous().iter().any(|u| u.scheme() == "https")
            && target.scheme() == "http"
        {
            return attempt.error("WebFetch refuses HTTPS to HTTP redirects");
        } else if allow_local_target
            && attempt
                .previous()
                .first()
                .is_some_and(|u| u.origin() != target.origin())
        {
            return attempt.error("Redirect outside the reviewed local origin");
        }
        attempt.follow()
    })
}

fn selector(value: &str) -> Selector {
    Selector::parse(value).expect("static selector")
}

fn render_element(element: ElementRef<'_>, base: &reqwest::Url, text: &mut String, depth: usize) {
    if depth > 128 {
        return;
    }
    let tag = element.value().name();
    if matches!(
        tag,
        "script"
            | "style"
            | "svg"
            | "noscript"
            | "template"
            | "nav"
            | "footer"
            | "aside"
            | "form"
            | "button"
            | "iframe"
    ) || element.value().attr("hidden").is_some()
        || element.value().attr("aria-hidden") == Some("true")
        || matches!(
            element.value().attr("role"),
            Some("navigation" | "banner" | "contentinfo")
        )
    {
        return;
    }
    let block = matches!(
        tag,
        "p" | "div"
            | "section"
            | "article"
            | "main"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "li"
            | "tr"
            | "pre"
            | "blockquote"
            | "br"
    );
    if block {
        text.push('\n');
    }
    for child in element.children() {
        if let Some(value) = child.value().as_text() {
            text.push_str(value);
        } else if let Some(child) = ElementRef::wrap(child) {
            render_element(child, base, text, depth + 1);
        }
    }
    if tag == "a" {
        if let Some(href) = element
            .value()
            .attr("href")
            .filter(|href| !href.starts_with('#'))
        {
            if let Ok(url) = base.join(href) {
                if matches!(url.scheme(), "http" | "https") {
                    text.push_str(" (");
                    text.push_str(url.as_str());
                    text.push(')');
                }
            }
        }
    }
    if matches!(tag, "td" | "th") {
        text.push_str(" | ");
    }
    if block {
        text.push('\n');
    }
}

fn readable_html(html: &str, url: &reqwest::Url) -> (String, String) {
    let document = Html::parse_document(html);
    let title = document
        .select(&selector("title"))
        .next()
        .map(|title| title.text().collect::<String>())
        .unwrap_or_default();
    let main = document
        .select(&selector("main, [role=main]"))
        .next()
        .or_else(|| document.select(&selector("article")).next())
        .or_else(|| document.select(&selector("body")).next())
        .unwrap_or_else(|| document.root_element());
    let mut text = String::new();
    render_element(main, url, &mut text, 0);
    let text = text
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (title, text)
}

/// Ask for Markdown first so a server that negotiates it sends the source
/// instead of an HTML rendering; HTML and any other representation stay
/// acceptable, and per-request `headers` still override this default.
fn fetch_headers() -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE};
    HeaderMap::from_iter([
        (
            ACCEPT,
            HeaderValue::from_static("text/markdown, text/html, */*"),
        ),
        (
            ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.9"),
        ),
    ])
}

fn browser_retry_headers() -> reqwest::header::HeaderMap {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, USER_AGENT as UA_HEADER};
    HeaderMap::from_iter([
        (UA_HEADER, HeaderValue::from_static(BROWSER_USER_AGENT)),
        (
            ACCEPT,
            HeaderValue::from_static(
                "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
            ),
        ),
        (
            ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.9"),
        ),
        (
            HeaderName::from_static("sec-fetch-dest"),
            HeaderValue::from_static("document"),
        ),
        (
            HeaderName::from_static("sec-fetch-mode"),
            HeaderValue::from_static("navigate"),
        ),
        (
            HeaderName::from_static("sec-fetch-site"),
            HeaderValue::from_static("none"),
        ),
        (
            HeaderName::from_static("upgrade-insecure-requests"),
            HeaderValue::from_static("1"),
        ),
    ])
}

fn bare_mime(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn is_pdf_content(mime: &str, bytes: &[u8]) -> bool {
    mime == "application/pdf" || bytes.starts_with(b"%PDF-")
}

fn pdf_response_limit(content_type: &str, url: &reqwest::Url) -> usize {
    let mime = bare_mime(content_type);
    if mime == "application/pdf"
        || (mime == "application/octet-stream"
            && url.path().to_ascii_lowercase().ends_with(".pdf"))
    {
        MAX_PDF_RESPONSE_BYTES
    } else {
        MAX_RESPONSE_BYTES
    }
}

fn render_pdf_text_sync(bytes: &[u8], pages: Option<&str>) -> Result<(String, usize, Option<String>)> {
    let structure = crate::ocr::pdf::load_structure(bytes)
        .ok_or_else(|| anyhow!("Cannot read PDF: the PDF structure cannot be parsed"))?;
    let total = structure.document.get_pages().len();
    if total == 0 {
        bail!("The PDF has no pages");
    }
    let (effective_pages, range_note) = if pages.is_some() || total <= PDF_AUTO_PAGE_LIMIT {
        (pages.map(str::to_owned), None)
    } else {
        (
            Some(format!("1-{PDF_AUTO_PAGE_LIMIT}")),
            Some(format!(
                "PDF has {total} pages; showing pages 1-{PDF_AUTO_PAGE_LIMIT}. Pass pages (e.g. \"11-20\") to read more."
            )),
        )
    };
    let (first, last) = crate::ocr::pdf::selected_pages(effective_pages.as_deref(), total)?;
    let content = (first..=last)
        .map(|page| {
            let extracted = if structure.decrypted {
                crate::ocr::pdf::extract_page(&structure.document, page as u32)
            } else {
                crate::ocr::pdf::ExtractedPage {
                    text: String::new(),
                    failed: true,
                }
            };
            if extracted.failed {
                format!(
                    "--- Page {page} (text layer unreadable) ---\n[Page {page}: the PDF text layer could not be extracted]"
                )
            } else {
                format!("--- Page {page} ---\n{}", extracted.text.trim_end())
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok((content, total, range_note))
}

async fn render_pdf_page_async(
    page: Page,
    input: Value,
    event_tx: Option<mpsc::Sender<EngineEvent>>,
) -> Result<Value> {
    if page.truncated {
        bail!(
            "PDF exceeded the {} MiB download limit and was truncated; cannot parse reliably",
            MAX_PDF_RESPONSE_BYTES / (1024 * 1024)
        );
    }
    let requested_pages = input["pages"]
        .as_str()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    let bytes_for_count = page.bytes.clone();
    let total_pages = tokio::task::spawn_blocking(move || {
        crate::ocr::pdf::load_structure(&bytes_for_count)
            .map(|s| s.document.get_pages().len())
    })
    .await?
    .ok_or_else(|| anyhow!("Cannot read PDF from {}: the PDF structure cannot be parsed", page.final_url))?;
    if total_pages == 0 {
        bail!("The PDF has no pages");
    }
    let (effective_pages, range_note) = if requested_pages.is_some() || total_pages <= PDF_AUTO_PAGE_LIMIT {
        (requested_pages, None)
    } else {
        (
            Some(format!("1-{PDF_AUTO_PAGE_LIMIT}")),
            Some(format!(
                "PDF has {total_pages} pages; showing pages 1-{PDF_AUTO_PAGE_LIMIT}. Pass pages (e.g. \"11-20\") to read more."
            )),
        )
    };
    let sender = match event_tx {
        Some(tx) => tx,
        None => {
            let (tx, mut rx) = mpsc::channel(32);
            tokio::spawn(async move { while rx.recv().await.is_some() {} });
            tx
        }
    };
    let service = crate::ocr::service().map(|service| service.as_ref());
    let downloaded_bytes = page.bytes.len();
    let pdf_value = crate::ocr::pdf::read_pdf(crate::ocr::pdf::PdfReadRequest {
        display_path: PathBuf::from(&page.final_url),
        bytes: page.bytes,
        pages: effective_pages.as_deref(),
        use_layout: false,
        use_seal: None,
        use_table: None,
        use_formula: None,
        service,
        sender,
        digest: None,
        #[cfg(test)]
        exchange: None,
        #[cfg(test)]
        admission: None,
    })
    .await?;

    let text = pdf_value["content"].as_str().unwrap_or_default();
    let (text, collapsed) = super::base64_collapse::collapse(text);
    let offset = input["offset"].as_u64().unwrap_or(0) as usize;
    let limit = input["max_chars"]
        .as_u64()
        .unwrap_or(DEFAULT_CHARS as u64)
        .clamp(1, MAX_CHARS as u64) as usize;
    let total_chars = text.chars().count();
    let mut content: String = text.chars().skip(offset).take(limit).collect();
    let returned_chars = content.chars().count();
    let has_more = offset.saturating_add(returned_chars) < total_chars;
    if collapsed > 0 && !content.is_empty() {
        content.push('\n');
        content.push_str(&super::base64_collapse::note(collapsed));
    }
    let mut notes = Vec::new();
    if let Some(note) = range_note {
        notes.push(note);
    }
    if has_more {
        notes.push(
            "Additional extracted text is available by fetching this URL with next_offset as offset."
                .to_owned(),
        );
    }
    if total_chars == 0 {
        notes.push("No readable text was found in this PDF.".to_owned());
    }
    let mut result = json!({
        "url": page.final_url,
        "title": "",
        "content_type": page.content_type,
        "format": "pdf",
        "pages": total_pages,
        "content": content,
        "downloaded_bytes": downloaded_bytes,
        "total_extracted_chars": total_chars,
        "returned_chars": returned_chars,
        "offset": offset,
        "max_chars": limit,
        "truncated": has_more || offset > 0,
        "source_truncated": false,
        "next_offset": if has_more { Some(offset + returned_chars) } else { None },
        "note": if notes.is_empty() { None } else { Some(notes.join(" ")) },
    });
    if let Some(ocr_pages) = pdf_value.get("ocr_pages") {
        result["ocr_pages"] = ocr_pages.clone();
    }
    if let Some(partial) = pdf_value.get("partial") {
        result["partial"] = partial.clone();
    }
    if let Some(via) = page.via {
        result["via"] = Value::String(via.to_owned());
    }
    Ok(result)
}

fn page_result(
    input: &Value,
    url: &str,
    content_type: &str,
    bytes: &[u8],
    source_truncated: bool,
) -> Result<Value> {
    // Media types may carry parameters and any letter case; classify by the
    // bare type so `Text/Markdown; charset=utf-8` stays Markdown.
    let mime = bare_mime(content_type);
    let raw = input["raw"].as_bool().unwrap_or(false);
    if !raw && is_pdf_content(&mime, bytes) {
        if source_truncated {
            bail!(
                "PDF exceeded the {} MiB download limit and was truncated; cannot parse reliably",
                MAX_PDF_RESPONSE_BYTES / (1024 * 1024)
            );
        }
        let requested_pages = input["pages"]
            .as_str()
            .map(str::trim)
            .filter(|p| !p.is_empty());
        let (pdf_text, total_pages, range_note) = render_pdf_text_sync(bytes, requested_pages)?;
        let (text, collapsed) = super::base64_collapse::collapse(&pdf_text);
        let offset = input["offset"].as_u64().unwrap_or(0) as usize;
        let limit = input["max_chars"]
            .as_u64()
            .unwrap_or(DEFAULT_CHARS as u64)
            .clamp(1, MAX_CHARS as u64) as usize;
        let total_chars = text.chars().count();
        let mut content: String = text.chars().skip(offset).take(limit).collect();
        let returned_chars = content.chars().count();
        let has_more = offset.saturating_add(returned_chars) < total_chars;
        if collapsed > 0 && !content.is_empty() {
            content.push('\n');
            content.push_str(&super::base64_collapse::note(collapsed));
        }
        let mut notes = Vec::new();
        if let Some(note) = range_note {
            notes.push(note);
        }
        if has_more {
            notes.push(
                "Additional extracted text is available by fetching this URL with next_offset as offset."
                    .to_owned(),
            );
        }
        return Ok(json!({
            "url": url,
            "title": "",
            "content_type": content_type,
            "format": "pdf",
            "pages": total_pages,
            "content": content,
            "downloaded_bytes": bytes.len(),
            "total_extracted_chars": total_chars,
            "returned_chars": returned_chars,
            "offset": offset,
            "max_chars": limit,
            "truncated": has_more || offset > 0,
            "source_truncated": false,
            "next_offset": if has_more { Some(offset + returned_chars) } else { None },
            "note": if notes.is_empty() { None } else { Some(notes.join(" ")) },
        }));
    }
    let markdown = mime == "text/markdown";
    let is_text = mime.starts_with("text/")
        || ["json", "xml", "javascript"]
            .iter()
            .any(|kind| mime.contains(kind));
    if !is_text {
        bail!("Unsupported content type {content_type}; WebFetch reads text, HTML, and PDF pages");
    }
    let body = String::from_utf8_lossy(bytes);
    // Markdown may contain literal HTML blocks; only HTML media types and
    // unlabeled markup are converted to readable text.
    let is_html = !markdown
        && (mime.contains("html")
            || body.trim_start().starts_with("<!DOCTYPE html")
            || body.trim_start().starts_with("<html"));
    let (title, text) = if is_html && !raw {
        readable_html(&body, &http_url(url)?)
    } else {
        (String::new(), body.into_owned())
    };
    let (text, collapsed) = super::base64_collapse::collapse(&text);
    let offset = input["offset"].as_u64().unwrap_or(0) as usize;
    let limit = input["max_chars"]
        .as_u64()
        .unwrap_or(DEFAULT_CHARS as u64)
        .clamp(1, MAX_CHARS as u64) as usize;
    let total_chars = text.chars().count();
    let mut content: String = text.chars().skip(offset).take(limit).collect();
    let returned_chars = content.chars().count();
    let has_more = offset.saturating_add(returned_chars) < total_chars;
    if collapsed > 0 && !content.is_empty() {
        content.push('\n');
        content.push_str(&super::base64_collapse::note(collapsed));
    }
    Ok(json!({
        "url":url, "title":title, "content_type":content_type,
        "format":if raw { "raw" } else if is_html { "readable_text" } else if markdown { "markdown" } else { "text" },
        "content":content, "downloaded_bytes":bytes.len(), "total_extracted_chars":total_chars,
        "returned_chars":returned_chars, "offset":offset, "max_chars":limit,
        "truncated":source_truncated || has_more || offset > 0, "source_truncated":source_truncated,
        "next_offset":if has_more { Some(offset + returned_chars) } else { None },
        "note":if source_truncated { Some("The response exceeded the 2 MiB download limit; totals describe only the fetched prefix. Use a more specific page or endpoint.") }
            else if has_more { Some("Additional extracted text is available by fetching this URL with next_offset as offset.") }
            else if total_chars == 0 { Some("No readable text was found. The page may require JavaScript or a different content endpoint.") } else { None }
    }))
}

async fn read_bounded(response: reqwest::Response) -> Result<(Vec<u8>, bool)> {
    read_bounded_limit(response, MAX_RESPONSE_BYTES).await
}

async fn read_bounded_limit(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let remaining = max_bytes.saturating_sub(bytes.len());
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if chunk.len() > remaining {
            return Ok((bytes, true));
        }
    }
    Ok((bytes, false))
}

fn is_cacheable(input: &Value) -> bool {
    input["headers"]
        .as_object()
        .map_or(true, |headers| headers.is_empty())
}

/// Reader fallback is for public pages only, and never for raw reads, a URL
/// already pointing at the reader itself, or a request carrying custom headers
/// that may hold credentials: those must not be forwarded to a third party.
fn jina_fallback_allowed(input: &Value, url: &reqwest::Url) -> bool {
    is_cacheable(input)
        && !sensitive_query(url)
        && !input["raw"].as_bool().unwrap_or(false)
        && !crate::permissions::web_fetch::requires_local_approval(url.as_str())
        && url.host_str().map_or(true, |host| {
            !host.trim_end_matches('.').eq_ignore_ascii_case("r.jina.ai")
        })
}

/// Statuses where a second reader attempt is worth the extra request. A 404
/// stays a normal error rather than being retried through another service.
/// Only transport/HTTP failures from the direct request qualify; other errors
/// (unsupported content types, policy refusals) are not retried elsewhere.
fn should_fallback_on_error(error: &anyhow::Error) -> bool {
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<reqwest::Error>())
    {
        // Redirect refusals and loops are policy decisions, not transport
        // failures; retrying through the reader would bypass the guard.
        Some(error) if error.is_redirect() => false,
        Some(error) => match error.status() {
            Some(status) => {
                matches!(status.as_u16(), 401 | 403 | 406 | 429) || status.is_server_error()
            }
            None => true,
        },
        None => false,
    }
}

/// Reqwest's `Display` omits the redirect-policy reason, so keep the source
/// chain in the message the model sees.
fn error_chain(error: &anyhow::Error) -> String {
    let mut message = error.to_string();
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error.as_ref());
    while let Some(cause) = current {
        let text = cause.to_string();
        if !text.is_empty() && !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        current = cause.source();
    }
    message
}

/// Detect unrendered client-side template placeholders such as Angular/Vue
/// `{{news.byLine}}` so CSR shells with lengthy boilerplate still fall back.
fn has_unrendered_template(text: &str) -> bool {
    let mut count = 0usize;
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        if let Some(end) = after.find("}}") {
            let inner = after[..end].trim();
            if !inner.is_empty() && inner.len() <= 80 && !inner.contains('\n') {
                count += 1;
                if count >= 3 {
                    return true;
                }
            }
            rest = &after[end + 2..];
        } else {
            break;
        }
    }
    false
}

/// Detect Jina Reader HTTP 200 responses that actually report an upstream HTTP
/// error or access-denied page (e.g. `Warning: Target URL returned error 403`).
fn detect_jina_soft_error(content_type: &str, bytes: &[u8]) -> Option<String> {
    let mime = bare_mime(content_type);
    if !mime.starts_with("text/") && !mime.contains("markdown") && !mime.is_empty() {
        return None;
    }
    let prefix_len = bytes.len().min(4096);
    let prefix = String::from_utf8_lossy(&bytes[..prefix_len]);
    for line in prefix.lines().take(20) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Warning: Target URL returned error ") {
            return Some(format!("Target URL returned error {rest}"));
        }
    }
    let lower = prefix.to_ascii_lowercase();
    let title_blocked = [
        "title: access denied",
        "title: 403 forbidden",
        "title: 400 bad request",
        "title: attention required! | cloudflare",
        "title: just a moment...",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if title_blocked
        && (bytes.len() < 4096
            || lower.contains("you don't have permission to access")
            || lower.contains("access denied"))
    {
        let title = prefix
            .lines()
            .find(|l| l.trim_start().to_ascii_lowercase().starts_with("title:"))
            .map(str::trim)
            .unwrap_or("Access Denied");
        return Some(title.to_owned());
    }
    None
}

/// A large HTML download that yields almost no readable text — or unrendered
/// template placeholders — is usually a client-side rendered shell; a reader
/// or headless browser may still return its content.
fn is_thin_html(page: &Page, result: &Value, input: &Value) -> bool {
    !input["raw"].as_bool().unwrap_or(false)
        && page.content_type.to_ascii_lowercase().contains("html")
        && result["format"] == "readable_text"
        && ((page.bytes.len() >= THIN_HTML_MIN_BYTES
            && result["total_extracted_chars"].as_u64().unwrap_or(0) < THIN_HTML_CHARS)
            || has_unrendered_template(result["content"].as_str().unwrap_or_default()))
}

fn async_client(
    proxy: Option<&str>,
    allow_local_target: bool,
    plaintext: Option<(String, bool)>,
) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .default_headers(fetch_headers())
        .timeout(FETCH_TIMEOUT)
        .connect_timeout(FETCH_CONNECT_TIMEOUT)
        .user_agent(USER_AGENT)
        .redirect(redirect_policy(allow_local_target, plaintext));
    if allow_local_target {
        // A host proxy variable must not hijack a loopback or private request,
        // and a local URL must never be sent to an external proxy either.
        builder = builder.no_proxy();
    } else if let Some(proxy) = proxy.map(str::trim).filter(|value| !value.is_empty()) {
        builder = builder.proxy(reqwest::Proxy::all(proxy)?);
    }
    Ok(builder.build()?)
}

fn blocking_client(
    proxy: Option<&str>,
    allow_local_target: bool,
) -> Result<reqwest::blocking::Client> {
    let mut builder = reqwest::blocking::Client::builder()
        .default_headers(fetch_headers())
        .timeout(FETCH_TIMEOUT)
        .connect_timeout(FETCH_CONNECT_TIMEOUT)
        .user_agent(USER_AGENT)
        .redirect(redirect_policy(allow_local_target, None));
    if allow_local_target {
        builder = builder.no_proxy();
    } else if let Some(proxy) = proxy.map(str::trim).filter(|value| !value.is_empty()) {
        builder = builder.proxy(reqwest::Proxy::all(proxy)?);
    }
    Ok(builder.build()?)
}

async fn direct_page_async(
    client: &reqwest::Client,
    url: &reqwest::Url,
    input: &Value,
) -> Result<Page> {
    let custom_headers = input["headers"].as_object();
    let send_once = |use_browser_headers: bool| {
        let mut request = client.get(url.clone());
        if use_browser_headers {
            request = request.headers(browser_retry_headers());
        }
        if let Some(headers) = custom_headers {
            for (key, value) in headers {
                if let Some(value) = value.as_str() {
                    request = request.header(key, value);
                }
            }
        }
        request.send()
    };
    let response = match send_once(false).await?.error_for_status() {
        Ok(resp) => resp,
        Err(error)
            if is_cacheable(input)
                && error
                    .status()
                    .is_some_and(|s| matches!(s.as_u16(), 403 | 406)) =>
        {
            // Retry once with standard browser headers when the site rejects
            // the default bot/markdown negotiation headers.
            match send_once(true).await {
                Ok(retry_resp) => match retry_resp.error_for_status() {
                    Ok(ok) => ok,
                    Err(_) => return Err(error.into()),
                },
                Err(_) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    let final_url = response.url().to_string();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/plain")
        .to_string();
    let max_bytes = pdf_response_limit(&content_type, response.url());
    let (bytes, truncated) = read_bounded_limit(response, max_bytes).await?;
    Ok(Page {
        final_url,
        content_type,
        bytes,
        truncated,
        via: None,
    })
}

async fn reader_page_async(
    client: &reqwest::Client,
    url: &reqwest::Url,
    reader: &WebFetchReaderConfig,
) -> Result<Page> {
    match reader {
        WebFetchReaderConfig::Jina {
            base_url,
            engine,
            headers,
            ..
        } => {
            let base = base_url.as_deref().unwrap_or(JINA_READER_BASE);
            let mut request = client
                .get(format!("{base}{}", url.as_str()))
                .header(reqwest::header::ACCEPT, "text/markdown")
                .timeout(JINA_TIMEOUT);
            if let Some(api_key) = reader.resolve_api_key() {
                request = request.bearer_auth(api_key);
            }
            let effective_engine = engine.as_deref().map(str::trim).filter(|e| !e.is_empty());
            if let Some(engine) = effective_engine {
                request = request.header("X-Engine", engine);
            }
            for (k, v) in headers {
                request = request.header(k, v);
            }
            let response = request.send().await?.error_for_status()?;
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
                .unwrap_or_else(|| "text/markdown".to_owned());
            let (bytes, truncated) = read_bounded(response).await?;
            if bytes.is_empty() {
                bail!("Jina Reader returned an empty response");
            }
            if let Some(reason) = detect_jina_soft_error(&content_type, &bytes) {
                bail!("Jina Reader target error: {reason}");
            }
            Ok(Page {
                final_url: url.to_string(),
                content_type,
                bytes,
                truncated,
                via: Some("jina_reader"),
            })
        }
        WebFetchReaderConfig::Firecrawl {
            base_url, headers, ..
        } => {
            let Some(api_key) = reader.resolve_api_key() else {
                bail!("Firecrawl API key is not configured");
            };
            let endpoint = base_url.as_deref().unwrap_or(DEFAULT_FIRECRAWL_BASE);
            let mut request = client
                .post(endpoint)
                .bearer_auth(api_key)
                .json(&json!({
                    "url": url.as_str(),
                    "formats": ["markdown"],
                }))
                .timeout(JINA_TIMEOUT);
            for (k, v) in headers {
                request = request.header(k, v);
            }
            let response = request.send().await?.error_for_status()?;
            let (bytes, truncated) = read_bounded(response).await?;
            let body: Value = serde_json::from_slice(&bytes)
                .map_err(|e| anyhow!("Invalid Firecrawl JSON response: {e}"))?;
            if body["success"].as_bool() == Some(false) {
                let err = body["error"].as_str().unwrap_or("scrape failed");
                bail!("Firecrawl error: {err}");
            }
            let markdown = body["data"]["markdown"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("Firecrawl returned empty markdown"))?;
            Ok(Page {
                final_url: url.to_string(),
                content_type: "text/markdown; charset=utf-8".to_owned(),
                bytes: markdown.as_bytes().to_vec(),
                truncated,
                via: Some("firecrawl"),
            })
        }
        WebFetchReaderConfig::Prefix {
            base_url, headers, ..
        } => {
            let mut request = client
                .get(format!("{base_url}{}", url.as_str()))
                .header(reqwest::header::ACCEPT, "text/markdown, text/html, */*")
                .timeout(JINA_TIMEOUT);
            if let Some(api_key) = reader.resolve_api_key() {
                request = request.bearer_auth(api_key);
            }
            for (k, v) in headers {
                request = request.header(k, v);
            }
            let response = request.send().await?.error_for_status()?;
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
                .unwrap_or_else(|| "text/markdown".to_owned());
            let (bytes, truncated) = read_bounded(response).await?;
            if bytes.is_empty() {
                bail!("External reader returned an empty response");
            }
            Ok(Page {
                final_url: url.to_string(),
                content_type,
                bytes,
                truncated,
                via: Some("external_reader"),
            })
        }
    }
}

async fn try_readers_async(
    client: &reqwest::Client,
    url: &reqwest::Url,
    readers: &[WebFetchReaderConfig],
) -> std::result::Result<Page, Vec<String>> {
    let mut errors = Vec::new();
    for reader in readers {
        let label = match reader {
            WebFetchReaderConfig::Jina { .. } => "Jina Reader",
            WebFetchReaderConfig::Firecrawl { .. } => "Firecrawl",
            WebFetchReaderConfig::Prefix { .. } => "External reader",
        };
        match reader_page_async(client, url, reader).await {
            Ok(page) => return Ok(page),
            Err(err) => errors.push(format!("{label} fallback failed: {}", error_chain(&err))),
        }
    }
    Err(errors)
}

async fn try_playwright_page_async(
    url: &reqwest::Url,
    proxy: Option<&str>,
    settings: &WebFetchSettings,
    data_root: Option<&std::path::Path>,
    allow_local_target: bool,
) -> Result<Page> {
    let chrome_path = settings.effective_chrome_path();
    let out = super::web_playwright::fetch_page_via_playwright(
        url,
        proxy,
        chrome_path.as_deref(),
        data_root,
        allow_local_target,
        MAX_RESPONSE_BYTES,
    )
    .await?;
    Ok(Page {
        final_url: out.final_url,
        content_type: out.content_type,
        bytes: out.bytes,
        truncated: out.truncated,
        via: Some("playwright_chrome"),
    })
}

/// `fetch`, plus a proxy fixed by configuration and a reader endpoint that
/// tests can point at a local mock.
#[cfg(test)]
async fn fetch_with_options(input: Value, proxy: Option<&str>, jina_base: &str) -> Result<Value> {
    let settings = WebFetchSettings {
        playwright_fallback: false,
        chrome_path: None,
        readers: Some(vec![WebFetchReaderConfig::Jina {
            base_url: Some(jina_base.to_owned()),
            api_key_env: None,
            api_key: None,
            engine: None,
            headers: HashMap::new(),
        }]),
    };
    fetch_with_settings(input, proxy, &settings, None, None, false).await
}

async fn fetch_with_settings(
    input: Value,
    proxy: Option<&str>,
    settings: &WebFetchSettings,
    data_root: Option<&std::path::Path>,
    event_tx: Option<mpsc::Sender<EngineEvent>>,
    upgraded: bool,
) -> Result<Value> {
    let url = http_url(
        input["url"]
            .as_str()
            .ok_or_else(|| anyhow!("url required"))?,
    )?;
    let cacheable = is_cacheable(&input);
    if cacheable {
        if let Some(page) = cached(url.as_str()).filter(|page| !upgraded || page.via.is_none()) {
            return render_page(page, input, event_tx).await;
        }
    }
    let allow_local_target = crate::permissions::web_fetch::requires_local_approval(url.as_str());
    let client = async_client(proxy, allow_local_target, None)?;
    let readers = settings.effective_readers();
    let use_playwright = settings.effective_playwright_fallback();

    let direct_page = match direct_page_async(&client, &url, &input).await {
        Ok(page) => page,
        Err(error) => {
            if upgraded && cacheable && !sensitive_query(&url) {
                if let Some(reason) = upgrade_failure(&error, &url) {
                    return Err(reason.into());
                }
            }
            if !upgraded && jina_fallback_allowed(&input, &url) && should_fallback_on_error(&error)
            {
                let mut fallback_errors = Vec::new();
                if !readers.is_empty() {
                    match try_readers_async(&client, &url, &readers).await {
                        Ok(page) => {
                            let result = render_page(page.clone(), input, event_tx).await?;
                            if cacheable {
                                remember(url.as_str(), &page);
                            }
                            return Ok(result);
                        }
                        Err(errs) => fallback_errors.extend(errs),
                    }
                }
                if use_playwright {
                    match try_playwright_page_async(
                        &url,
                        proxy,
                        settings,
                        data_root,
                        allow_local_target,
                    )
                    .await
                    {
                        Ok(page) => {
                            let result = render_page(page.clone(), input, event_tx).await?;
                            if cacheable {
                                remember(url.as_str(), &page);
                            }
                            return Ok(result);
                        }
                        Err(pw_err) => fallback_errors.push(format!(
                            "Playwright fallback failed: {}",
                            error_chain(&pw_err)
                        )),
                    }
                }
                if !fallback_errors.is_empty() {
                    return Err(anyhow!(
                        "WebFetch failed: {}; {}",
                        error_chain(&error),
                        fallback_errors.join("; ")
                    ));
                }
            }
            return Err(anyhow!(error_chain(&error)));
        }
    };

    // A rendering failure is not a transport failure: unsupported binary
    // content such as images or archives must not go to a third-party reader.
    let result = render_page(direct_page.clone(), input.clone(), event_tx.clone())
        .await
        .map_err(|error| anyhow!(error_chain(&error)))?;

    if !upgraded
        && jina_fallback_allowed(&input, &url)
        && is_thin_html(&direct_page, &result, &input)
    {
        if !readers.is_empty() {
            if let Ok(page) = try_readers_async(&client, &url, &readers).await {
                if let Ok(reader_result) =
                    render_page(page.clone(), input.clone(), event_tx.clone()).await
                {
                    if !is_thin_html(&page, &reader_result, &input) {
                        if cacheable {
                            remember(url.as_str(), &page);
                        }
                        return Ok(reader_result);
                    }
                }
            }
        }
        if use_playwright {
            if let Ok(page) = try_playwright_page_async(
                &url,
                proxy,
                settings,
                data_root,
                allow_local_target,
            )
            .await
            {
                if let Ok(pw_result) = render_page(page.clone(), input, event_tx).await {
                    if cacheable {
                        remember(url.as_str(), &page);
                    }
                    return Ok(pw_result);
                }
            }
        }
    }
    if cacheable {
        remember(url.as_str(), &direct_page);
    }
    Ok(result)
}

pub(super) async fn fetch_model_with_settings(
    input: Value,
    proxy: Option<&str>,
    settings: &WebFetchSettings,
    data_root: Option<&std::path::Path>,
    event_tx: Option<mpsc::Sender<EngineEvent>>,
    upgraded: bool,
) -> Result<Value> {
    fetch_with_settings(input, proxy, settings, data_root, event_tx, upgraded).await
}

pub(super) async fn fetch_model(
    input: Value,
    proxy: Option<&str>,
    upgraded: bool,
) -> Result<Value> {
    let settings = WebFetchSettings::default();
    fetch_with_settings(input, proxy, &settings, None, None, upgraded).await
}

#[cfg(test)]
async fn fetch_with_proxy(input: Value, proxy: Option<&str>) -> Result<Value> {
    fetch_model(input, proxy, false).await
}

#[cfg(test)]
async fn fetch(input: Value) -> Result<Value> {
    fetch_with_proxy(input, None).await
}

fn fetch_blocking_with_options(
    input: Value,
    proxy: Option<&str>,
    jina_base: &str,
    upgraded: bool,
) -> Result<Value> {
    let url = http_url(
        input["url"]
            .as_str()
            .ok_or_else(|| anyhow!("url required"))?,
    )?;
    let cacheable = is_cacheable(&input);
    if cacheable {
        if let Some(page) = cached(url.as_str()).filter(|page| !upgraded || page.via.is_none()) {
            return page.render(&input);
        }
    }
    let allow_local_target = crate::permissions::web_fetch::requires_local_approval(url.as_str());
    let client = blocking_client(proxy, allow_local_target)?;

    let direct_page = match direct_page_blocking(&client, &url, &input) {
        Ok(page) => page,
        Err(error) => {
            if upgraded && cacheable && !sensitive_query(&url) {
                if let Some(reason) = upgrade_failure(&error, &url) {
                    return Err(reason.into());
                }
            }
            if !upgraded && jina_fallback_allowed(&input, &url) && should_fallback_on_error(&error)
            {
                match jina_page_blocking(&client, &url, jina_base) {
                    Ok(page) => {
                        let result = page.render(&input)?;
                        if cacheable {
                            remember(url.as_str(), &page);
                        }
                        return Ok(result);
                    }
                    Err(jina_error) => {
                        return Err(anyhow!(
                            "WebFetch failed: {}; Jina Reader fallback failed: {}",
                            error_chain(&error),
                            error_chain(&jina_error)
                        ))
                    }
                }
            }
            return Err(anyhow!(error_chain(&error)));
        }
    };

    let result = direct_page
        .render(&input)
        .map_err(|error| anyhow!(error_chain(&error)))?;

    if !upgraded
        && jina_fallback_allowed(&input, &url)
        && is_thin_html(&direct_page, &result, &input)
    {
        if let Ok(page) = jina_page_blocking(&client, &url, jina_base) {
            if let Ok(reader_result) = page.render(&input) {
                if cacheable {
                    remember(url.as_str(), &page);
                }
                return Ok(reader_result);
            }
        }
    }
    if cacheable {
        remember(url.as_str(), &direct_page);
    }
    Ok(result)
}

pub(super) fn fetch_blocking(input: Value, upgraded: bool) -> Result<Value> {
    fetch_blocking_with_options(input, None, JINA_READER_BASE, upgraded)
}

fn direct_page_blocking(
    client: &reqwest::blocking::Client,
    url: &reqwest::Url,
    input: &Value,
) -> Result<Page> {
    let custom_headers = input["headers"].as_object();
    let send_once = |use_browser_headers: bool| {
        let mut request = client.get(url.clone());
        if use_browser_headers {
            request = request.headers(browser_retry_headers());
        }
        if let Some(headers) = custom_headers {
            for (key, value) in headers {
                if let Some(value) = value.as_str() {
                    request = request.header(key, value);
                }
            }
        }
        request.send()
    };
    let response = match send_once(false)?.error_for_status() {
        Ok(resp) => resp,
        Err(error)
            if is_cacheable(input)
                && error
                    .status()
                    .is_some_and(|s| matches!(s.as_u16(), 403 | 406)) =>
        {
            match send_once(true) {
                Ok(retry_resp) => match retry_resp.error_for_status() {
                    Ok(ok) => ok,
                    Err(_) => return Err(error.into()),
                },
                Err(_) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    let final_url = response.url().to_string();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/plain")
        .to_string();
    let max_bytes = pdf_response_limit(&content_type, response.url());
    let mut bytes = Vec::new();
    response
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > max_bytes;
    bytes.truncate(max_bytes);
    Ok(Page {
        final_url,
        content_type,
        bytes,
        truncated,
        via: None,
    })
}

fn jina_page_blocking(
    client: &reqwest::blocking::Client,
    url: &reqwest::Url,
    jina_base: &str,
) -> Result<Page> {
    let default_jina = WebFetchReaderConfig::default_jina();
    let mut request = client
        .get(format!("{jina_base}{}", url.as_str()))
        .header(reqwest::header::ACCEPT, "text/markdown")
        .timeout(JINA_TIMEOUT);
    if let Some(api_key) = default_jina.resolve_api_key() {
        request = request.bearer_auth(api_key);
    }
    if let WebFetchReaderConfig::Jina { engine: Some(engine), .. } = &default_jina {
        request = request.header("X-Engine", engine);
    }
    let response = request.send()?.error_for_status()?;
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_else(|| "text/markdown".to_owned());
    let mut bytes = Vec::new();
    response
        .take(MAX_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > MAX_RESPONSE_BYTES;
    bytes.truncate(MAX_RESPONSE_BYTES);
    if bytes.is_empty() {
        bail!("Jina Reader returned an empty response");
    }
    if let Some(reason) = detect_jina_soft_error(&content_type, &bytes) {
        bail!("Jina Reader target error: {reason}");
    }
    Ok(Page {
        final_url: url.to_string(),
        content_type,
        bytes,
        truncated,
        via: Some("jina_reader"),
    })
}

fn clipped(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

fn plain(value: &str) -> String {
    Html::parse_fragment(
        value
            .trim()
            .trim_start_matches("<![CDATA[")
            .trim_end_matches("]]>"),
    )
    .root_element()
    .text()
    .collect::<Vec<_>>()
    .join(" ")
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ")
}

fn parse_search(source: &str, body: &str) -> Vec<Value> {
    let mut results = Vec::new();
    let mut urls = HashSet::new();
    let mut add = |title: String, url: String, snippet: String| {
        if let Ok(url) = http_url(&url) {
            if !title.is_empty() && urls.insert(url.to_string()) && results.len() < 8 {
                results.push(json!({"title":clipped(&title, 200), "url":url.as_str(), "snippet":clipped(&snippet, 700)}));
            }
        }
    };
    if source == "duckduckgo_html" {
        let document = Html::parse_document(body);
        for result in document.select(&selector(".result")) {
            if let Some(link) = result.select(&selector("a.result__a")).next() {
                let href = link.value().attr("href").unwrap_or("");
                let url = reqwest::Url::parse("https://duckduckgo.com")
                    .unwrap()
                    .join(href)
                    .ok()
                    .map(|url| {
                        url.query_pairs()
                            .find(|(key, _)| key == "uddg")
                            .map(|(_, value)| value.into_owned())
                            .unwrap_or_else(|| url.to_string())
                    })
                    .unwrap_or_default();
                let snippet = result
                    .select(&selector(".result__snippet"))
                    .next()
                    .map(|el| el.text().collect::<String>())
                    .unwrap_or_default();
                add(link.text().collect(), url, snippet);
            }
        }
    } else {
        let items = regex::Regex::new(r"(?is)<item\b[^>]*>(.*?)</item>").unwrap();
        let tag = |item: &str, name: &str| -> String {
            regex::Regex::new(&format!(r"(?is)<{name}\b[^>]*>(.*?)</{name}>"))
                .unwrap()
                .captures(item)
                .and_then(|capture| capture.get(1))
                .map(|value| plain(value.as_str()))
                .unwrap_or_default()
        };
        for item in items.captures_iter(body) {
            add(
                tag(&item[1], "title"),
                tag(&item[1], "link"),
                tag(&item[1], "description"),
            );
        }
    }
    results
}

async fn search_provider(
    client: reqwest::Client,
    source: &'static str,
    url: String,
) -> Result<(&'static str, Vec<Value>)> {
    let response = client.get(url).send().await?.error_for_status()?;
    let (bytes, truncated) = read_bounded(response).await?;
    if truncated {
        bail!("Search response exceeded the download limit");
    }
    let results = parse_search(source, &String::from_utf8_lossy(&bytes));
    if results.is_empty() {
        bail!(
            "No usable results returned (the provider may be unavailable or showing a challenge)"
        );
    }
    Ok((source, results))
}

async fn search_urls(query: &str, endpoints: Vec<(&'static str, String)>) -> Result<Value> {
    let client = reqwest::Client::builder()
        .timeout(SEARCH_TIMEOUT)
        .connect_timeout(Duration::from_secs(3))
        .user_agent(USER_AGENT)
        .build()?;
    let mut pending = FuturesUnordered::new();
    for (source, url) in endpoints {
        let client = client.clone();
        pending.push(async move { (source, search_provider(client, source, url).await) });
    }
    let mut failures = Vec::new();
    while let Some((source, result)) = pending.next().await {
        match result {
            Ok((source, results)) => {
                return Ok(json!({"query":query,"source":source,"results":results}))
            }
            Err(error) => failures.push(format!("{source}: {}", error.without_url_if_reqwest())),
        }
    }
    bail!("Web search unavailable: {}", failures.join("; "))
}

pub(super) async fn search(input: Value) -> Result<Value> {
    let query = input["query"]
        .as_str()
        .filter(|q| !q.trim().is_empty())
        .ok_or_else(|| anyhow!("A nonempty query is required"))?;
    if query.chars().count() > 2_000 {
        bail!("Search queries must be at most 2000 characters");
    }
    let encoded = urlencoding::encode(query);
    search_urls(
        query,
        vec![
            (
                "duckduckgo_html",
                format!("https://html.duckduckgo.com/html/?q={encoded}"),
            ),
            (
                "bing_rss",
                format!("https://www.bing.com/search?q={encoded}&format=rss"),
            ),
        ],
    )
    .await
}

trait SafeError {
    fn without_url_if_reqwest(&self) -> String;
}
impl SafeError for anyhow::Error {
    fn without_url_if_reqwest(&self) -> String {
        if let Some(error) = self.downcast_ref::<reqwest::Error>() {
            if let Some(status) = error.status() {
                format!("HTTP {status}")
            } else if error.is_timeout() {
                "provider timed out".into()
            } else {
                "provider request failed".into()
            }
        } else {
            self.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_timeouts_allow_cold_proxies_and_redirects() {
        assert_eq!(FETCH_CONNECT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(FETCH_TIMEOUT, Duration::from_secs(30));
        assert_eq!(JINA_TIMEOUT, Duration::from_secs(30));
        assert!(FETCH_CONNECT_TIMEOUT < FETCH_TIMEOUT);
        assert!(JINA_TIMEOUT >= FETCH_TIMEOUT);
    }

    #[test]
    fn user_agent_names_the_product_and_its_version() {
        assert!(USER_AGENT.contains("DeepSeekCode/"), "{USER_AGENT}");
        assert!(
            USER_AGENT.contains(env!("CARGO_PKG_VERSION")),
            "{USER_AGENT}"
        );
        assert!(
            !USER_AGENT.to_ascii_lowercase().contains("claude"),
            "{USER_AGENT}"
        );
    }

    #[test]
    fn readable_page_omits_markup_and_keeps_main_links() {
        let html = format!("<html><head><title>Release notes</title><script>{}</script></head><body><nav>Navigation</nav><main><header><h1>Release 4</h1></header><p>更快的回复 &amp; tools.</p><a href='/docs'>Read docs</a><script>secret()</script><style>css</style><div hidden>hidden</div></main><footer>Footer</footer></body></html>", "x".repeat(800_000));
        let result = page_result(
            &json!({}),
            "https://example.org/changelog",
            "text/html",
            html.as_bytes(),
            false,
        )
        .unwrap();
        let content = result["content"].as_str().unwrap();
        assert!(content.contains("Release 4"));
        assert!(content.contains("更快的回复 & tools."));
        assert!(content.contains("https://example.org/docs"));
        for removed in ["Navigation", "secret", "css", "hidden", "Footer"] {
            assert!(!content.contains(removed));
        }
        assert!(content.len() < 200);
        assert_eq!(result["format"], "readable_text");
    }

    #[test]
    fn raw_and_readable_results_are_bounded_with_unicode_paging() {
        let body = "中文🙂".repeat(30_000);
        let result = page_result(
            &json!({"offset":2,"max_chars":4}),
            "https://example.org",
            "text/plain",
            body.as_bytes(),
            false,
        )
        .unwrap();
        assert_eq!(result["content"], "🙂中文🙂");
        assert_eq!(result["next_offset"], 6);
        assert_eq!(result["truncated"], true);
        let raw = page_result(
            &json!({"raw":true,"max_chars":999999}),
            "https://example.org",
            "text/html",
            body.as_bytes(),
            true,
        )
        .unwrap();
        assert_eq!(raw["returned_chars"], MAX_CHARS);
        assert_eq!(raw["source_truncated"], true);
        assert_eq!(raw["format"], "raw");
    }

    #[test]
    fn markdown_media_types_are_labeled_and_not_converted_as_html() {
        let body = "<html>\n# Heading\n";
        let result = page_result(
            &json!({}),
            "https://example.org/doc.md",
            "Text/Markdown; charset=utf-8",
            body.as_bytes(),
            false,
        )
        .unwrap();
        assert_eq!(result["format"], "markdown");
        assert_eq!(result["content"], body);
    }

    #[tokio::test]
    async fn both_fetch_clients_request_markdown() {
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let app = axum::Router::new().route(
            "/page",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let recorded = recorded.clone();
                async move {
                    recorded.lock().unwrap().push(
                        headers
                            .get(axum::http::header::ACCEPT)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_owned(),
                    );
                    "page body"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let async_page = fetch(json!({"url": format!("{base}/page?async")}))
            .await
            .unwrap();
        assert_eq!(async_page["content"], "page body");
        let url = format!("{base}/page?blocking");
        let blocking_page =
            tokio::task::spawn_blocking(move || fetch_blocking(json!({"url": url}), false))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(blocking_page["content"], "page body");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(
            seen.iter()
                .all(|accept| accept == "text/markdown, text/html, */*"),
            "{seen:?}"
        );
        server.abort();
    }

    #[test]
    fn collapses_long_base64_in_page_code() {
        use base64::Engine;
        let json = format!("{{\"request\":\"{}\"}}", "x".repeat(20_000));
        let blob = base64::engine::general_purpose::STANDARD.encode(json.as_bytes());
        let html = format!("<html><head><title>Request</title></head><body><main><p>Example payload:</p><pre>{blob}</pre><p>Done.</p></main></body></html>");
        let placeholder = format!(
            "[base64 data omitted: about {} bytes decoded, looks like JSON]",
            json.len()
        );
        let result = page_result(
            &json!({}),
            "https://example.org/request",
            "text/html",
            html.as_bytes(),
            false,
        )
        .unwrap();
        let content = result["content"].as_str().unwrap();
        assert!(content.contains(&placeholder));
        assert!(content.contains("Example payload:"));
        assert!(content.contains("Done."));
        assert!(content
            .contains("(1 long base64 blocks were collapsed; read with raw: true to see them.)"));
        assert!(!content.contains(&blob[..64]));

        let raw = page_result(
            &json!({"raw":true}),
            "https://example.org/request",
            "text/html",
            html.as_bytes(),
            false,
        )
        .unwrap();
        assert!(raw["content"].as_str().unwrap().contains(&placeholder));
        assert!(!raw["content"].as_str().unwrap().contains(&blob[..64]));
    }

    #[test]
    fn parses_real_search_results_instead_of_instant_answers() {
        let html = "<div class='result'><a class='result__a' href='//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Frelease'>Release notes</a><div class='result__snippet'>Latest &amp; fastest</div></div>";
        let results = parse_search("duckduckgo_html", html);
        assert_eq!(results[0]["url"], "https://example.org/release");
        assert_eq!(results[0]["snippet"], "Latest & fastest");
        let rss = "<rss><channel><item><title><![CDATA[Release &amp; updates]]></title><link>https://example.org/news?a=1&amp;b=2</link><description>New features</description></item></channel></rss>";
        let results = parse_search("bing_rss", rss);
        assert_eq!(results[0]["title"], "Release & updates");
        assert_eq!(results[0]["url"], "https://example.org/news?a=1&b=2");
        assert!(parse_search("duckduckgo_html", "<html>Verify you are human</html>").is_empty());
    }

    #[tokio::test]
    async fn failed_provider_does_not_delay_valid_provider_or_hide_total_failure() {
        let app = axum::Router::new()
            .route("/fail", axum::routing::get(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }))
            .route("/slow", axum::routing::get(|| async { tokio::time::sleep(Duration::from_secs(10)).await; "" }))
            .route("/ok", axum::routing::get(|| async { "<rss><item><title>Release</title><link>https://example.org/news</link><description>Latest</description></item></rss>" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let result = search_urls(
            "news",
            vec![
                ("duckduckgo_html", format!("{base}/fail")),
                ("bing_rss", format!("{base}/ok")),
            ],
        )
        .await
        .unwrap();
        assert_eq!(result["results"][0]["title"], "Release");
        let fast_result = tokio::time::timeout(
            Duration::from_secs(1),
            search_urls(
                "news",
                vec![
                    ("duckduckgo_html", format!("{base}/slow")),
                    ("bing_rss", format!("{base}/ok")),
                ],
            ),
        )
        .await;
        assert!(
            fast_result.is_ok(),
            "A slow provider must not hold up usable search results"
        );
        assert!(
            search_urls("news", vec![("duckduckgo_html", format!("{base}/fail"))])
                .await
                .is_err()
        );
        server.abort();
    }

    #[test]
    fn model_urls_upgrade_public_http_and_require_local_approval() {
        assert_eq!(
            model_url("http://example.com/a?b=1", false).unwrap(),
            "https://example.com/a?b=1"
        );
        assert_eq!(
            model_url("https://docs.rs/", false).unwrap(),
            "https://docs.rs/"
        );
        // Generic local-network approval is not a plaintext grant.
        assert!(model_url("http://127.0.0.1:8080/", true).is_err());
        assert!(model_url("http://localhost/", true).is_err());
        for url in [
            "http://localhost:3000/",
            "https://intranet/",
            "http://127.0.0.1/",
            "http://192.168.1.2/",
            "http://[::1]/",
            "http://app.localhost/",
            "ftp://example.com/",
        ] {
            assert!(model_url(url, false).is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn fetch_caches_pages_and_follows_redirects() {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new()
            .route(
                "/page",
                axum::routing::get(move || {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { "cached body" }
                }),
            )
            .route(
                "/same",
                axum::routing::get(|| async { axum::response::Redirect::temporary("/page") }),
            )
            .route(
                "/away",
                axum::routing::get(move || async move {
                    axum::response::Redirect::temporary(&format!("http://127.0.0.1:{port}/page"))
                }),
            )
            .route(
                "/loop",
                axum::routing::get(|| async { axum::response::Redirect::temporary("/loop") }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let base = format!("http://127.0.0.1:{port}");
        for _ in 0..2 {
            assert_eq!(
                fetch(json!({"url":format!("{base}/page")})).await.unwrap()["content"],
                "cached body"
            );
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            fetch(json!({"url":format!("{base}/same")})).await.unwrap()["content"],
            "cached body"
        );
        let away = fetch(json!({"url":format!("{base}/away")})).await.unwrap();
        assert_eq!(away["content"], "cached body");
        assert_eq!(away["url"], format!("http://127.0.0.1:{port}/page"));
        assert!(away["redirect_url"].is_null());
        let error = fetch(json!({"url":format!("{base}/loop")}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("too many redirects"), "{error}");
        server.abort();
    }

    /// A minimal HTTP proxy that answers absolute-form requests, so tests can
    /// exercise public URLs without touching the network.
    type MockResponse = (u16, Vec<(String, String)>, Vec<u8>);

    async fn spawn_mock_proxy<F>(handler: F) -> (String, std::sync::Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str) -> MockResponse + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let handler = std::sync::Arc::new(handler);
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                let recorded = recorded.clone();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                        }
                        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&buffer);
                    let target = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or_default()
                        .to_owned();
                    let accept_markdown = request.lines().any(|line| {
                        line.to_ascii_lowercase()
                            .starts_with("accept: text/markdown")
                    });
                    recorded
                        .lock()
                        .unwrap()
                        .push(format!("{target}\naccept_markdown={accept_markdown}"));
                    let (status, headers, body) = handler(&target);
                    let reason = match status {
                        200 => "OK",
                        302 => "Found",
                        403 => "Forbidden",
                        _ => "Status",
                    };
                    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
                    for (name, value) in headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str(&format!(
                        "Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    ));
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn plaintext_grant_binds_redirects_and_bypasses_cache_and_reader() {
        let (proxy, seen) = spawn_mock_proxy(|target| match target.rsplit('/').next().unwrap() {
            "same" => (302, vec![("Location".into(), "/ok".into())], vec![]),
            "other" => (
                302,
                vec![("Location".into(), "http://other.example/ok".into())],
                vec![],
            ),
            "private" => (
                302,
                vec![("Location".into(), "http://127.0.0.1/secret".into())],
                vec![],
            ),
            "credential" => (
                302,
                vec![("Location".into(), "/ok?access_token=redactme".into())],
                vec![],
            ),
            "fail" => (503, vec![], vec![]),
            _ => (200, vec![], b"ok".to_vec()),
        })
        .await;
        let origin = "http://grant.example";
        let once_url = format!("{origin}/same");
        let run = |path: &str, scope: &str, exact: bool| {
            let input = json!({"url":format!("{origin}/{path}")});
            let scope = scope.to_owned();
            let proxy = proxy.clone();
            async move { execute_approved_http_fetch_async(input, Some(&proxy), &scope, exact).await }
        };
        assert!(run("ok", &once_url, true).await.is_err());
        assert!(run("same", "http://other.example", false).await.is_err());
        assert!(seen.lock().unwrap().is_empty());
        assert!(run("same", &once_url, true).await.is_err());
        for path in ["other", "private", "credential", "fail"] {
            let error = run(path, origin, false).await.unwrap_err().to_string();
            assert!(!error.contains("redactme"));
        }
        assert_eq!(seen.lock().unwrap().len(), 5);
        for _ in 0..2 {
            let page = run("same", origin, false).await.unwrap();
            assert_eq!(page["transport"], "plaintext_http");
            assert_eq!(page["warning"], "Fetched over unencrypted HTTP.");
            assert_eq!(page["content"], "ok");
        }
        assert_eq!(seen.lock().unwrap().len(), 9);
        assert!(cached(&once_url).is_none());
    }

    #[tokio::test]
    async fn plaintext_rejects_model_grants_and_credential_inputs() {
        let forged = json!({"url":"http://localhost/", "approved_scope":"http://localhost", "exact_request":false});
        assert!(super::super::execute_web_fetch_async(forged, None)
            .await
            .is_err());
        for input in [
            json!({"url":"http://user:redactme@example.org/"}),
            json!({"url":"http://example.org/?api%5fkey=redactme"}),
            json!({"url":"http://example.org/", "headers":{"Authorization":"redactme"}}),
        ] {
            let err = validate_plaintext_http_input(&input).unwrap_err();
            assert!(!err.to_string().contains("redactme"));
        }
    }

    #[tokio::test]
    async fn failed_upgrade_only_probes_https_and_signals_engine() {
        let (proxy, seen) = spawn_mock_proxy(|_| (403, vec![], vec![])).await;
        let input = json!({"url":"http://upgrade.example/page", "approved":true});
        let error = super::super::execute_web_fetch_async(input, Some(&proxy))
            .await
            .unwrap_err();
        assert!(error.is::<HttpFallbackRequired>(), "{error:#}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].starts_with("upgrade.example:443"));
    }

    #[tokio::test]
    async fn explicit_proxy_routes_fetch_requests() {
        let (proxy, seen) = spawn_mock_proxy(|_| {
            (
                200,
                vec![("Content-Type".into(), "text/plain".into())],
                b"proxied body".to_vec(),
            )
        })
        .await;
        let result = fetch_with_proxy(json!({"url":"http://public.example/page"}), Some(&proxy))
            .await
            .unwrap();
        assert_eq!(result["content"], "proxied body");
        assert!(result["via"].is_null());
        let seen = seen.lock().unwrap();
        assert!(
            seen[0].starts_with("http://public.example/page"),
            "the proxy must receive the absolute request URL: {seen:?}"
        );
    }

    #[tokio::test]
    async fn local_targets_bypass_a_configured_proxy() {
        let app = axum::Router::new().route("/page", axum::routing::get(|| async { "local body" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        // Port 1 has no listener: routing the local request through this proxy
        // would fail instead of returning the page.
        let result = fetch_with_proxy(
            json!({"url": format!("{base}/page")}),
            Some("http://127.0.0.1:1"),
        )
        .await
        .unwrap();
        assert_eq!(result["content"], "local body");
        server.abort();
    }

    #[tokio::test]
    async fn public_cross_host_redirects_are_followed() {
        let (proxy, seen) = spawn_mock_proxy(|target| {
            if target.contains("docs.public.example") {
                (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    b"<html><head><title>Docs</title></head><body><main><p>Cross host docs page.</p></main></body></html>"
                        .to_vec(),
                )
            } else {
                (
                    302,
                    vec![("Location".into(), "http://docs.public.example/page".into())],
                    Vec::new(),
                )
            }
        })
        .await;
        let result = fetch_with_proxy(json!({"url":"http://public.example/start"}), Some(&proxy))
            .await
            .unwrap();
        assert!(result["content"]
            .as_str()
            .unwrap()
            .contains("Cross host docs page."));
        assert_eq!(result["url"], "http://docs.public.example/page");
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|request| request.starts_with("http://docs.public.example/page")),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn public_redirect_to_local_address_is_refused() {
        let leaked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits = leaked.clone();
        let app = axum::Router::new().route(
            "/secret",
            axum::routing::get(move || {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { "internal secret" }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let internal = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (proxy, _) = spawn_mock_proxy(move |_| {
            (
                302,
                vec![(
                    "Location".into(),
                    format!("http://127.0.0.1:{}/secret", internal.port()),
                )],
                Vec::new(),
            )
        })
        .await;
        let error = fetch_with_proxy(json!({"url":"http://public.example/away"}), Some(&proxy))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("local or private"), "{error}");
        assert_eq!(
            leaked.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a public redirect must not reach the internal server"
        );
        server.abort();
    }

    #[tokio::test]
    async fn jina_reader_fallback_covers_http_errors_and_thin_html() {
        let shell = format!(
            "<!DOCTYPE html><html><head><title>App</title></head><body><div id='app'></div><script>{}</script></body></html>",
            "x".repeat(2048)
        );
        let (proxy, seen) = spawn_mock_proxy(move |target| {
            if target.contains("jina.test") {
                (
                    200,
                    vec![("Content-Type".into(), "text/markdown".into())],
                    b"# Reader article\n\nReader extracted content.".to_vec(),
                )
            } else if target.contains("/shell") {
                (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    shell.clone().into_bytes(),
                )
            } else {
                (
                    403,
                    vec![("Content-Type".into(), "text/plain".into())],
                    b"Forbidden".to_vec(),
                )
            }
        })
        .await;
        for path in ["article", "shell"] {
            let result = fetch_with_options(
                json!({"url":format!("http://public.example/{path}")}),
                Some(&proxy),
                "http://jina.test/",
            )
            .await
            .unwrap();
            assert_eq!(result["via"], "jina_reader", "{path}");
            assert_eq!(result["url"], format!("http://public.example/{path}"));
            assert!(result["content"]
                .as_str()
                .unwrap()
                .contains("Reader extracted content."));
        }
        let seen = seen.lock().unwrap();
        for path in ["article", "shell"] {
            assert!(
                seen.iter().any(|request| request
                    .starts_with(&format!("http://jina.test/http://public.example/{path}"))
                    && request.contains("accept_markdown=true")),
                "{path}: {seen:?}"
            );
        }
    }

    #[tokio::test]
    async fn custom_headers_disable_the_reader_fallback() {
        let (proxy, seen) = spawn_mock_proxy(|_| {
            (
                403,
                vec![("Content-Type".into(), "text/plain".into())],
                b"Forbidden".to_vec(),
            )
        })
        .await;
        let error = fetch_with_options(
            json!({"url":"http://public.example/private","headers":{"Authorization":"Bearer secret"}}),
            Some(&proxy),
            "http://jina.test/",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("403"), "{error}");
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            1,
            "a request with custom headers must not be sent to the reader: {seen:?}"
        );
        assert!(
            !seen
                .iter()
                .any(|request| request.starts_with("http://jina.test/")),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn binary_pages_do_not_use_the_reader_fallback() {
        let (proxy, seen) = spawn_mock_proxy(|_| {
            (
                200,
                vec![("Content-Type".into(), "image/png".into())],
                vec![0x89, b'P', b'N', b'G'],
            )
        })
        .await;
        let error = fetch_with_options(
            json!({"url":"http://public.example/image.png"}),
            Some(&proxy),
            "http://jina.test/",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("Unsupported content type"), "{error}");
        let seen = seen.lock().unwrap();
        assert!(
            !seen
                .iter()
                .any(|request| request.starts_with("http://jina.test/")),
            "unsupported binary content must not be retried through the reader: {seen:?}"
        );
    }

    #[tokio::test]
    async fn uppercase_html_content_type_still_triggers_the_reader_fallback() {
        let shell = format!(
            "<!DOCTYPE html><html><head><title>App</title></head><body><div id='app'></div><script>{}</script></body></html>",
            "x".repeat(2048)
        );
        let (proxy, _) = spawn_mock_proxy(move |target| {
            if target.contains("jina.test") {
                (
                    200,
                    vec![("Content-Type".into(), "text/markdown".into())],
                    b"reader content".to_vec(),
                )
            } else {
                (
                    200,
                    vec![("Content-Type".into(), "Text/HTML".into())],
                    shell.clone().into_bytes(),
                )
            }
        })
        .await;
        let result = fetch_with_options(
            json!({"url":"http://public.example/uppercase-shell"}),
            Some(&proxy),
            "http://jina.test/",
        )
        .await
        .unwrap();
        assert_eq!(result["via"], "jina_reader");
        assert_eq!(result["content"], "reader content");
    }

    #[tokio::test]
    async fn reader_html_pages_are_cleaned_instead_of_returned_as_markup() {
        let (proxy, _) = spawn_mock_proxy(|target| {
            if target.contains("jina.test") {
                (
                    200,
                    vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
                    b"<html><head><title>Reader</title></head><body><main><p>Reader HTML content</p></main></body></html>"
                        .to_vec(),
                )
            } else {
                (
                    403,
                    vec![("Content-Type".into(), "text/plain".into())],
                    b"Forbidden".to_vec(),
                )
            }
        })
        .await;
        let result = fetch_with_options(
            json!({"url":"http://public.example/reader-html"}),
            Some(&proxy),
            "http://jina.test/",
        )
        .await
        .unwrap();
        assert_eq!(result["via"], "jina_reader");
        let content = result["content"].as_str().unwrap();
        assert_eq!(content, "Reader HTML content");
        assert!(!content.contains("<p>"), "{content}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_fetch_uses_the_same_reader_fallback() {
        let (proxy, _) = spawn_mock_proxy(|target| {
            if target.contains("jina.test") {
                (
                    200,
                    vec![("Content-Type".into(), "text/markdown".into())],
                    b"blocking reader content".to_vec(),
                )
            } else {
                (
                    500,
                    vec![("Content-Type".into(), "text/plain".into())],
                    b"failure".to_vec(),
                )
            }
        })
        .await;
        let result = tokio::task::spawn_blocking(move || {
            fetch_blocking_with_options(
                json!({"url":"http://public.example/blocking"}),
                Some(&proxy),
                "http://jina.test/",
                false,
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result["via"], "jina_reader");
        assert_eq!(result["content"], "blocking reader content");
    }

    #[tokio::test]
    async fn local_failures_do_not_use_the_reader_fallback() {
        let reader_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reader_counter = reader_hits.clone();
        let reader = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reader_base = format!("http://{}/", reader.local_addr().unwrap());
        let reader_server = tokio::spawn(async move {
            axum::serve(
                reader,
                axum::Router::new().fallback(move || {
                    let counter = reader_counter.clone();
                    async move {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        "unexpected reader response"
                    }
                }),
            )
            .await
            .unwrap();
        });
        let app = axum::Router::new().route(
            "/fail",
            axum::routing::get(|| async { axum::http::StatusCode::FORBIDDEN }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let error = fetch_with_options(json!({"url":format!("{base}/fail")}), None, &reader_base)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("403"), "{error}");
        assert_eq!(
            reader_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "local URLs must not be retried through the reader"
        );
        server.abort();
        reader_server.abort();
    }

    #[tokio::test]
    async fn fetch_caps_download_and_rejects_http_errors() {
        let app = axum::Router::new()
            .route(
                "/large",
                axum::routing::get(|| async { "a".repeat(MAX_RESPONSE_BYTES + 100) }),
            )
            .route(
                "/missing",
                axum::routing::get(|| async { axum::http::StatusCode::NOT_FOUND }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let result = fetch(json!({"url":format!("{base}/large")})).await.unwrap();
        assert_eq!(result["downloaded_bytes"], MAX_RESPONSE_BYTES);
        assert_eq!(result["source_truncated"], true);
        assert_eq!(result["returned_chars"], DEFAULT_CHARS);
        assert!(fetch(json!({"url":format!("{base}/missing")}))
            .await
            .is_err());
        server.abort();
    }

    #[test]
    fn detects_jina_soft_errors_and_unrendered_templates() {
        let jina_403 = b"Title: Access Denied\n\nURL Source: https://www.nasdaq.com/articles/test\n\nWarning: Target URL returned error 403: Forbidden\n\nMarkdown Content:\nYou don't have permission to access";
        assert!(detect_jina_soft_error("text/markdown", jina_403).is_some());

        let jina_400 = b"Title: 400 Bad Request\n\nWarning: Target URL returned error 400: Bad Request\n";
        assert!(detect_jina_soft_error("text/markdown", jina_400).is_some());

        let jina_ok = b"Title: Real News\n\nURL Source: https://example.com/news\n\nMarkdown Content:\nStocks moved today.";
        assert!(detect_jina_soft_error("text/markdown", jina_ok).is_none());

        let template_shell = "{{news.byLine}}, {{news.distributor}} - {{getTimeformat(news.publicationTime)}} {{news.disclaimer}} Important legal disclaimer text repeated to exceed 200 chars.";
        assert!(has_unrendered_template(template_shell));
        assert!(!has_unrendered_template("Normal article mentioning {{one_placeholder}} once."));
    }

    #[tokio::test]
    async fn jina_soft_403_falls_through_to_next_reader_and_is_not_cached() {
        let (proxy, seen) = spawn_mock_proxy(|target| {
            if target.contains("jina.test") {
                (
                    200,
                    vec![("Content-Type".into(), "text/markdown".into())],
                    b"Title: Access Denied\n\nWarning: Target URL returned error 403: Forbidden\n\nMarkdown Content:\nYou don't have permission".to_vec(),
                )
            } else if target.contains("backup.test") {
                (
                    200,
                    vec![("Content-Type".into(), "text/markdown".into())],
                    b"# Backup Reader\n\nRecovered article body.".to_vec(),
                )
            } else {
                (
                    403,
                    vec![("Content-Type".into(), "text/plain".into())],
                    b"Forbidden".to_vec(),
                )
            }
        })
        .await;
        let settings = WebFetchSettings {
            playwright_fallback: false,
            chrome_path: None,
            readers: Some(vec![
                WebFetchReaderConfig::Jina {
                    base_url: Some("http://jina.test/".into()),
                    api_key_env: None,
                    api_key: None,
                    engine: Some("browser".into()),
                    headers: HashMap::new(),
                },
                WebFetchReaderConfig::Prefix {
                    base_url: "http://backup.test/".into(),
                    api_key_env: None,
                    api_key: None,
                    headers: HashMap::new(),
                },
            ]),
        };
        let result = fetch_with_settings(
            json!({"url": "http://public.example/soft-403-chain"}),
            Some(&proxy),
            &settings,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result["via"], "external_reader");
        assert!(result["content"]
            .as_str()
            .unwrap()
            .contains("Recovered article body."));
        let seen = seen.lock().unwrap();
        assert!(seen.iter().any(|u| u.contains("jina.test")));
        assert!(seen.iter().any(|u| u.contains("backup.test")));
    }

    #[tokio::test]
    async fn unrendered_template_html_triggers_reader_fallback() {
        let fidelity_shell = format!(
            "<!DOCTYPE html><html><head><title>News</title></head><body><main><p>{{{{news.byLine}}}}, {{{{news.distributor}}}} - {{{{getTimeformat(news.publicationTime)}}}} {{{{news.disclaimer}}}}</p><p>{}</p></main></body></html>",
            "Legal disclaimer boilerplate. ".repeat(30)
        );
        let (proxy, _) = spawn_mock_proxy(move |target| {
            if target.contains("jina.test") {
                (
                    200,
                    vec![("Content-Type".into(), "text/markdown".into())],
                    b"# Rendered News\n\nReal article content from reader.".to_vec(),
                )
            } else {
                (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    fidelity_shell.clone().into_bytes(),
                )
            }
        })
        .await;
        let result = fetch_with_options(
            json!({"url": "http://public.example/template-shell"}),
            Some(&proxy),
            "http://jina.test/",
        )
        .await
        .unwrap();
        assert_eq!(result["via"], "jina_reader");
        assert!(result["content"]
            .as_str()
            .unwrap()
            .contains("Real article content from reader."));
    }

    #[tokio::test]
    async fn browser_header_retry_recovers_from_403_and_decompresses_gzip() {
        use flate2::{write::GzEncoder, Compression};
        use std::io::Write;

        let app = axum::Router::new().route(
            "/gzip-ua",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                let ua = headers
                    .get(axum::http::header::USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                let lang = headers
                    .get(axum::http::header::ACCEPT_LANGUAGE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if !ua.contains("Chrome/") || lang.is_empty() {
                    return (
                        axum::http::StatusCode::FORBIDDEN,
                        axum::http::HeaderMap::new(),
                        b"bot blocked".to_vec(),
                    );
                }
                let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
                encoder
                    .write_all(b"<html><body><main><p>Compressed browser article</p></main></body></html>")
                    .unwrap();
                let gz = encoder.finish().unwrap();
                let mut resp_headers = axum::http::HeaderMap::new();
                resp_headers.insert(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("text/html; charset=utf-8"),
                );
                resp_headers.insert(
                    axum::http::header::CONTENT_ENCODING,
                    axum::http::HeaderValue::from_static("gzip"),
                );
                (axum::http::StatusCode::OK, resp_headers, gz)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let result = fetch(json!({"url": format!("{base}/gzip-ua")}))
            .await
            .unwrap();
        assert_eq!(result["format"], "readable_text");
        assert_eq!(result["content"], "Compressed browser article");
        server.abort();
    }

    #[tokio::test]
    async fn pdf_download_extracts_text_async_and_sync() {
        // Build a minimal valid 1-page PDF in memory with lopdf.
        use lopdf::{dictionary, content::{Content, Operation}, Document, Object, Stream};
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![50.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("After the Close Market Report 2026-12-10")]),
                Operation::new("ET", vec![]),
            ],
        };
        let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![page_id.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut pdf_bytes = Vec::new();
        doc.save_to(&mut pdf_bytes).unwrap();

        let pdf_for_route = pdf_bytes.clone();
        let app = axum::Router::new().route(
            "/report.pdf",
            axum::routing::get(move || {
                let body = pdf_for_route.clone();
                async move {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/pdf")],
                        body,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let async_res = fetch(json!({"url": format!("{base}/report.pdf")}))
            .await
            .unwrap();
        assert_eq!(async_res["format"], "pdf");
        assert_eq!(async_res["pages"], 1);
        assert!(
            async_res["content"]
                .as_str()
                .unwrap()
                .contains("After the Close Market Report 2026-12-10"),
            "{async_res}"
        );

        let url_sync = format!("{base}/report.pdf");
        let sync_res = tokio::task::spawn_blocking(move || {
            fetch_blocking(json!({"url": url_sync}), false)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(sync_res["format"], "pdf");
        assert_eq!(sync_res["pages"], 1);
        assert!(sync_res["content"]
            .as_str()
            .unwrap()
            .contains("After the Close Market Report 2026-12-10"));
        server.abort();
    }

    #[tokio::test]
    #[ignore = "Public network smoke test, run explicitly"]
    async fn live_public_search_and_changelog() {
        let started = std::time::Instant::now();
        let results = search(json!({"query":"OpenAI Codex changelog"}))
            .await
            .unwrap();
        println!(
            "Live search: source={}, results={}, elapsed_ms={}",
            results["source"],
            results["results"].as_array().unwrap().len(),
            started.elapsed().as_millis()
        );
        let started = std::time::Instant::now();
        let page = fetch(json!({"url":"https://developers.openai.com/codex/changelog"}))
            .await
            .unwrap();
        println!("Live changelog: downloaded_bytes={}, extracted_chars={}, returned_chars={}, truncated={}, elapsed_ms={}", page["downloaded_bytes"], page["total_extracted_chars"], page["returned_chars"], page["truncated"], started.elapsed().as_millis());
        assert!(page["returned_chars"].as_u64().unwrap() <= DEFAULT_CHARS as u64);
    }
}
