//! TinyFish: web, news and paper search (`GET api.search.tinyfish.ai`) and a
//! page reader that renders in a browser (`POST api.fetch.tinyfish.ai`).
//! Both are free up to a daily allowance.
//! https://docs.tinyfish.ai/tinysearch/api/search

use super::spec::{FilterSupport, Price};
use super::{Adapter, Call, Output, ProviderSpec};
use crate::context::AppContext;
use crate::errors::SearchError;
use crate::page::Page;
use crate::types::{FailureCategory, Mode, SearchResult};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const SEARCH: &str = "https://api.search.tinyfish.ai";
const FETCH: &str = "https://api.fetch.tinyfish.ai";

pub static SPEC: ProviderSpec = ProviderSpec {
    name: "tinyfish",
    env_keys: &["TINYFISH_API_KEY"],
    modes: &[Mode::General, Mode::News, Mode::Academic, Mode::Deep, Mode::Extract],
    filters: FilterSupport {
        freshness: true,
        domains: true,
        country: true,
        lang: true,
    },
    // One page of results.
    max_count: 10,
    timeout: Duration::from_secs(20),
    billed_on_send: false,
    price: Price {
        per_call: 0,
        per_extra_result: 0,
        included_results: 0,
    },
};

pub struct TinyFish {
    ctx: Arc<AppContext>,
}

impl TinyFish {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self { ctx }
    }

    fn api_key(&self) -> String {
        super::key_for(&self.ctx.config, &SPEC)
    }
}

/// The query string. Paper search takes no date window, only a first year.
fn params(call: &Call<'_>) -> Vec<(&'static str, String)> {
    let opts = call.opts;
    let mut q = vec![("query", call.query.to_string())];
    let days = opts.freshness.as_deref().and_then(super::freshness_days);
    match call.mode {
        Mode::Academic => {
            q.push(("domain_type", "research_paper".into()));
            if let Some(d) = days {
                q.push(("pub_year_min", super::date_days_ago(d)[..4].to_string()));
            }
        }
        mode => {
            let news = mode == Mode::News;
            if news {
                q.push(("domain_type", "news".into()));
            }
            if let Some(d) = days.or(news.then_some(7)) {
                q.push(("recency_minutes", (d * 1440).to_string()));
            }
        }
    }
    if !opts.include_domains.is_empty() {
        q.push(("include_domains", opts.include_domains.join(",")));
    }
    if !opts.exclude_domains.is_empty() {
        q.push(("exclude_domains", opts.exclude_domains.join(",")));
    }
    if let Some(c) = &opts.country {
        q.push(("location", c.to_ascii_uppercase()));
    }
    if let Some(l) = &opts.lang {
        q.push(("language", l.to_ascii_lowercase()));
    }
    q
}

#[derive(Deserialize)]
struct SearchAnswer {
    #[serde(default)]
    results: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    title: Option<String>,
    url: Option<String>,
    snippet: Option<String>,
    date: Option<String>,
}

fn parse_search(data: SearchAnswer, count: u16) -> Output {
    let results = data
        .results
        .into_iter()
        .filter_map(|r| {
            Some(SearchResult {
                url: r.url.filter(|u| u.starts_with("http"))?,
                title: r.title.unwrap_or_default(),
                snippet: r.snippet.unwrap_or_default().trim().to_string(),
                source: "tinyfish".to_string(),
                published: r.date.filter(|d| !d.is_empty()),
                image_url: None,
                extra: None,
            })
        })
        .take(count as usize)
        .collect();
    Output { results, ..Output::default() }
}

#[derive(Deserialize)]
struct FetchAnswer {
    #[serde(default)]
    results: Vec<FetchedPage>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct FetchedPage {
    final_url: Option<String>,
    title: Option<String>,
    text: Option<String>,
}

async fn parse_fetch(data: FetchAnswer, url: &str, fresh: bool) -> Result<Output, SearchError> {
    let Some(page) = data.results.into_iter().next() else {
        let why = data.errors.first().map(|e| e["error"].as_str().unwrap_or("no content").to_string());
        return Err(SearchError::Api {
            provider: "tinyfish",
            code: "not_read",
            message: why.unwrap_or_else(|| "no content".into()),
            status: None,
        });
    };
    let title = page.title.filter(|t| !t.trim().is_empty());
    let mut body = page.text.unwrap_or_default();
    if let Some(t) = title.as_deref().filter(|_| !body.trim_start().starts_with("# ")) {
        body = format!("# {t}\n\n{body}");
    }
    let mut out = super::direct::marked_output(
        "tinyfish",
        Page {
            final_url: page.final_url.filter(|u| !u.is_empty()).unwrap_or_else(|| url.to_string()),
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
        if !fresh {
            let mut extra = r.extra.take().unwrap_or_else(|| json!({}));
            extra["stamp"] = json!("TinyFish reader copy (its cache may have served it; age unknown)");
            r.extra = Some(extra);
        }
    }
    Ok(out)
}

#[async_trait]
impl Adapter for TinyFish {
    fn spec(&self) -> &'static ProviderSpec {
        &SPEC
    }

    fn is_configured(&self) -> bool {
        !self.api_key().is_empty()
    }

    /// The daily allowance used up answers 429 like a passing rate limit;
    /// waiting does not help until the next day.
    fn classify(&self, status: u16, body: &str) -> Option<FailureCategory> {
        (status == 429 && body.contains("free_allowance_exhausted")).then_some(FailureCategory::BillingQuota)
    }

    async fn call(&self, call: &Call<'_>) -> Result<Output, SearchError> {
        if !self.is_configured() {
            return Err(SearchError::AuthMissing { provider: "tinyfish" });
        }
        let client = &self.ctx.client;
        let key = self.api_key();
        if matches!(call.mode, Mode::Extract | Mode::Scrape) {
            crate::registry::rung_gate("tinyfish", call.query)?;
            let mut body = json!({
                "urls": [call.query],
                "format": "markdown",
                "per_url_timeout_ms": call.timeout.as_millis().saturating_sub(500).clamp(1, 110_000) as u64,
            });
            if call.opts.fresh {
                body["ttl"] = json!(0);
            }
            let resp = super::send(self, call.timeout, || client.post(FETCH).header("X-API-Key", &key).json(&body)).await?;
            return parse_fetch(resp.json().await?, call.query, call.opts.fresh).await;
        }
        let q = params(call);
        let resp = super::send(self, call.timeout, || client.get(SEARCH).header("X-API-Key", &key).query(&q)).await?;
        Ok(parse_search(resp.json().await?, call.count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SearchOpts;

    /// An answer recorded from the live API.
    #[test]
    fn a_recorded_search_answer_parses() {
        let data: SearchAnswer =
            serde_json::from_str(include_str!("../../tests/fixtures/tinyfish/search.json")).unwrap();
        let out = parse_search(data, 10);
        assert_eq!(out.results.len(), 2);
        assert!(out.results.iter().all(|r| r.url.starts_with("https://forum.restic.net/")));
        assert!(out.results[0].published.is_some());
    }

    /// The API refuses a date window on paper search and takes years there.
    #[test]
    fn paper_search_sends_a_year_and_no_window() {
        let opts = SearchOpts { freshness: Some("year".into()), ..SearchOpts::default() };
        let call = |mode| Call { mode, query: "q", count: 10, opts: &opts, timeout: Duration::from_secs(5) };
        let names = |mode| params(&call(mode)).into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        assert!(names(Mode::Academic).contains(&"pub_year_min"));
        assert!(!names(Mode::Academic).contains(&"recency_minutes"));
        assert!(names(Mode::General).contains(&"recency_minutes"));
    }
}
