//! Keenable: its own web index, searched by meaning (`POST /v1/search`), and
//! a page reader (`POST /v1/fetch`) that returns its indexed copy of a page,
//! or a live read when it has none or a fresh one is asked for.
//! https://docs.keenable.ai/api-reference

use super::spec::{FilterSupport, Price};
use super::{Adapter, Call, Output, ProviderSpec};
use crate::context::AppContext;
use crate::errors::SearchError;
use crate::page::Page;
use crate::types::{Mode, SearchResult};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const SEARCH: &str = "https://api.keenable.ai/v1/search";
const FETCH: &str = "https://api.keenable.ai/v1/fetch";
/// Page text asked for per search result; uncapped ones run to thousands.
const SNIPPET_CHARS: u32 = 1500;
/// Page text asked for per fetched page (the API's own default is 50,000).
const PAGE_CHARS: u32 = 1_000_000;

pub static SPEC: ProviderSpec = ProviderSpec {
    name: "keenable",
    env_keys: &["KEENABLE_API_KEY"],
    modes: &[Mode::General, Mode::News, Mode::Academic, Mode::Deep, Mode::Extract],
    filters: FilterSupport {
        freshness: true,
        domains: true,
        country: false,
        lang: false,
    },
    max_count: 50,
    timeout: Duration::from_secs(20),
    billed_on_send: false,
    price: Price {
        per_call: 4_000,
        per_extra_result: 0,
        included_results: 0,
    },
};

pub struct Keenable {
    ctx: Arc<AppContext>,
}

impl Keenable {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self { ctx }
    }

    fn api_key(&self) -> String {
        super::key_for(&self.ctx.config, &SPEC)
    }
}

/// One included site has its own field; several go into the query as `site:`
/// operators. Excluded entries must be bare hosts.
fn search_body(call: &Call<'_>) -> Value {
    let opts = call.opts;
    let mut b = json!({
        "query": call.query,
        "max_results": call.count,
        "snippet_max_length": SNIPPET_CHARS,
        // Answer cards Keenable writes itself are not web pages.
        "disable_cards": true,
    });
    match opts.include_domains.as_slice() {
        [] => {}
        [one] => b["site"] = json!(one),
        many => {
            let only = crate::types::SearchOpts { include_domains: many.to_vec(), ..Default::default() };
            b["query"] = json!(super::augment_query(call.query, &only));
        }
    }
    let hosts: Vec<&str> = opts
        .exclude_domains
        .iter()
        .map(|d| d.split('/').next().unwrap_or(d))
        .collect();
    if !hosts.is_empty() {
        b["exclude_domains"] = json!(hosts);
    }
    let days = opts
        .freshness
        .as_deref()
        .and_then(super::freshness_days)
        .or((call.mode == Mode::News).then_some(7));
    if let Some(days) = days {
        b["published_after"] = json!(format!("{days}d"));
    }
    b
}

#[derive(Deserialize)]
struct SearchAnswer {
    #[serde(default)]
    results: Vec<Hit>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Hit {
    title: Option<String>,
    url: Option<String>,
    description: Option<String>,
    snippet: Option<String>,
    published_at: Option<String>,
}

#[derive(Deserialize)]
struct Usage {
    sku: Option<String>,
    cost: Option<Cost>,
}

#[derive(Deserialize)]
struct Cost {
    amount: Option<f64>,
}

impl Usage {
    /// The list price it reports, in micro-USD (also reported while the
    /// free monthly allowance pays for it).
    fn micros(&self) -> Option<u64> {
        let usd = self.cost.as_ref()?.amount?;
        (usd.is_finite() && usd >= 0.0).then(|| (usd * 1e6).round() as u64)
    }
}

fn parse_search(data: SearchAnswer) -> Output {
    let cost_micros = data.usage.as_ref().and_then(Usage::micros);
    let results = data
        .results
        .into_iter()
        .filter_map(|r| {
            let url = r.url.filter(|u| u.starts_with("http"))?;
            let text = |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            Some(SearchResult {
                title: r.title.unwrap_or_default(),
                url,
                snippet: text(r.snippet).or_else(|| text(r.description)).unwrap_or_default(),
                source: "keenable".to_string(),
                published: r.published_at.filter(|d| !d.is_empty()),
                image_url: None,
                extra: None,
            })
        })
        .collect();
    Output { results, answers: Vec::new(), cost_micros }
}

#[derive(Deserialize)]
struct FetchAnswer {
    #[serde(default)]
    results: Vec<FetchedPage>,
}

#[derive(Deserialize)]
struct FetchedPage {
    url: Option<String>,
    title: Option<String>,
    content: Option<String>,
    usage: Option<Usage>,
    error: Option<FetchError>,
}

#[derive(Deserialize)]
struct FetchError {
    code: Option<String>,
    message: Option<String>,
}

/// The page as one result. `usage.sku` is `fetch` for Keenable's indexed
/// copy, whose age it does not say, and `fetch.live` for a live read.
async fn parse_fetch(data: FetchAnswer, url: &str) -> Result<Output, SearchError> {
    let Some(page) = data.results.into_iter().next() else {
        return Ok(Output::default());
    };
    if let Some(e) = page.error {
        return Err(SearchError::Api {
            provider: "keenable",
            code: "not_read",
            message: format!("{}: {}", e.code.unwrap_or_default(), e.message.unwrap_or_default()),
            status: None,
        });
    }
    let indexed = page.usage.as_ref().and_then(|u| u.sku.as_deref()) == Some("fetch");
    let cost = page.usage.as_ref().and_then(Usage::micros);
    let title = page.title.filter(|t| !t.trim().is_empty());
    let mut body = page.content.unwrap_or_default();
    if let Some(t) = title.as_deref().filter(|_| !body.trim_start().starts_with("# ")) {
        body = format!("# {t}\n\n{body}");
    }
    let mut out = super::direct::marked_output(
        "keenable",
        Page {
            final_url: page.url.unwrap_or_else(|| url.to_string()),
            status: 200,
            content_type: Some("text/markdown".to_string()),
            body,
            headers: reqwest::header::HeaderMap::new(),
        },
    )
    .await;
    if let Some(r) = out.results.first_mut() {
        if let Some(t) = title {
            r.title = t;
        }
        if indexed {
            let mut extra = r.extra.take().unwrap_or_else(|| json!({}));
            extra["stamp"] = json!("Keenable's indexed copy (age unknown; --fresh reads the page live)");
            r.extra = Some(extra);
        }
    }
    out.cost_micros = cost;
    Ok(out)
}

#[async_trait]
impl Adapter for Keenable {
    fn spec(&self) -> &'static ProviderSpec {
        &SPEC
    }

    fn is_configured(&self) -> bool {
        !self.api_key().is_empty()
    }

    async fn call(&self, call: &Call<'_>) -> Result<Output, SearchError> {
        if !self.is_configured() {
            return Err(SearchError::AuthMissing { provider: "keenable" });
        }
        let client = &self.ctx.client;
        let key = self.api_key();
        if matches!(call.mode, Mode::Extract | Mode::Scrape) {
            crate::registry::rung_gate("keenable", call.query)?;
            let mut body = json!({ "urls": [call.query], "content": { "max_chars": PAGE_CHARS } });
            if call.opts.fresh {
                body["retrieval"] = json!({ "max_age_hours": 0 });
            }
            let resp = super::send(self, call.timeout, || client.post(FETCH).header("X-API-Key", &key).json(&body)).await?;
            return parse_fetch(resp.json().await?, call.query).await;
        }
        let body = search_body(call);
        let resp = super::send(self, call.timeout, || client.post(SEARCH).header("X-API-Key", &key).json(&body)).await?;
        Ok(parse_search(resp.json().await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers recorded from the live API.
    #[test]
    fn a_recorded_search_answer_parses() {
        let data: SearchAnswer =
            serde_json::from_str(include_str!("../../tests/fixtures/keenable/search.json")).unwrap();
        let out = parse_search(data);
        assert_eq!(out.results.len(), 2);
        assert_eq!(out.results[0].url, "https://forum.restic.net/t/another-memory-usage-question/10783");
        assert!(out.results[0].snippet.contains("memory"));
        assert_eq!(out.results[0].published.as_deref(), Some("2026-04-08T12:07:51Z"));
        assert_eq!(out.cost_micros, Some(4_000));
    }

    #[tokio::test]
    async fn an_indexed_copy_is_stamped_and_an_unread_page_is_an_error() {
        let data: FetchAnswer =
            serde_json::from_str(include_str!("../../tests/fixtures/keenable/fetch.json")).unwrap();
        let out = parse_fetch(data, "https://example.com/a").await.unwrap();
        let stamp = out.results[0].extra.as_ref().unwrap()["stamp"].as_str().unwrap().to_string();
        assert!(stamp.starts_with("Keenable's indexed copy"));
        let failed: FetchAnswer = serde_json::from_str(
            r#"{"status":"failed","results":[{"url":"https://example.com/b","status":"no_content","error":{"code":"content_not_extracted","message":"no content"}}]}"#,
        )
        .unwrap();
        assert!(parse_fetch(failed, "https://example.com/b").await.is_err());
    }
}
