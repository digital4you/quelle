//! Firecrawl/Crawl4AI-style `/api/scrape` and `/api/extract` endpoints.
//!
//! - `POST /api/scrape`: scrapes a single `url`, a batch of `urls`, OR runs a
//!   search `query` -> scrapes the discovered pages in Markdown/text/HTML/links.
//! - `POST /api/extract`: scrapes `url`/`urls`/`query` and extracts structured
//!   JSON matching a user-supplied `prompt` and/or `schema` via the configured model.

use std::{collections::HashSet, convert::Infallible, sync::Arc, time::Duration};

use axum::{
    Json,
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use futures_util::stream::{self, FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;
use url::Url;

use crate::{
    App, Failure, REQUEST_TIMEOUT, admit,
    discovery::{CallerEngines, CallerKeys, Language, Query, RESULTS_PER_QUERY, SearchOptions},
    model::Message,
    pages::{self, ExtractOptions, OutputFormat, RenderMode, ScrapeOptions, ScrapedPage},
    privacy, problem,
    search::query_language,
    truncate,
};

const MAX_BATCH_URLS: usize = 50;

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ScrapeInput {
    url: Option<Url>,
    urls: Option<Vec<Url>>,
    query: Option<String>,
    language: Option<Language>,
    limit: Option<usize>,
    formats: Option<Vec<OutputFormat>>,
    #[serde(default = "default_true")]
    only_main_content: bool,
    #[serde(default)]
    include_tags: Vec<String>,
    #[serde(default)]
    exclude_tags: Vec<String>,
    #[serde(default)]
    render: RenderMode,
    wait_for: Option<u64>,
    wait_for_selector: Option<String>,
    scroll_steps: Option<u8>,
    #[serde(default)]
    actions: Vec<pages::PageAction>,
    max_age: Option<u64>,
    max_tokens: Option<usize>,
    chunk_tokens: Option<usize>,
    focus_query: Option<String>,
    max_pages: Option<usize>,
    #[serde(default)]
    stream: bool,
}

impl ScrapeInput {
    fn valid(&self) -> bool {
        let mode_count = usize::from(self.url.is_some())
            + usize::from(self.urls.is_some())
            + usize::from(self.query.is_some());
        if mode_count != 1 {
            return false;
        }
        if let Some(f) = &self.formats
            && f.is_empty()
        {
            return false;
        }
        if let Some(sel) = &self.wait_for_selector
            && !pages::valid_wait_selector(sel)
        {
            return false;
        }
        if let Some(steps) = self.scroll_steps
            && steps > 10
        {
            return false;
        }
        if !pages::valid_actions(&self.actions) {
            return false;
        }
        if let Some(t) = self.max_tokens
            && !(32..=200_000).contains(&t)
        {
            return false;
        }
        if let Some(t) = self.chunk_tokens
            && !(32..=4096).contains(&t)
        {
            return false;
        }
        if let Some(q) = &self.focus_query
            && q.chars().count() > 600
        {
            return false;
        }
        if let Some(p) = self.max_pages
            && !(1..=pages::MAX_PDF_MAX_PAGES).contains(&p)
        {
            return false;
        }
        if let Some(u) = &self.url {
            return pages::public_url(u.clone()).is_ok();
        }
        if let Some(urls) = &self.urls {
            if urls.is_empty() || urls.len() > MAX_BATCH_URLS {
                return false;
            }
            if let Some(limit) = self.limit
                && !(1..=MAX_BATCH_URLS).contains(&limit)
            {
                return false;
            }
            return urls.iter().all(|u| pages::public_url(u.clone()).is_ok());
        }
        if let Some(q) = &self.query {
            if let Some(limit) = self.limit
                && !(1..=RESULTS_PER_QUERY).contains(&limit)
            {
                return false;
            }
            return !q.trim().is_empty()
                && q.chars().count() <= 600
                && q.split_whitespace().count() <= 75;
        }
        false
    }
}

#[derive(Serialize)]
struct ScrapeErrorEntry {
    url: Url,
    error: &'static str,
}

#[derive(Serialize)]
struct ScrapeBatchOutput {
    data: Vec<ScrapedPage>,
    errors: Vec<ScrapeErrorEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
}

async fn scrape_stream_one(
    slots: Arc<tokio::sync::Semaphore>,
    url: Url,
    opts: ScrapeOptions,
    deadline: Instant,
) -> (Url, Result<ScrapedPage, pages::PageError>) {
    let res = tokio::time::timeout_at(deadline, async {
        let p = slots.acquire_owned().await.expect("page semaphore");
        pages::scrape(url.clone(), &opts, p, deadline).await
    })
    .await
    .unwrap_or(Err(pages::PageError::Timeout));
    (url, res)
}

pub async fn scrape_handle(State(app): State<Arc<App>>, req: Request<Body>) -> Response {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let keys = CallerKeys::read(req.headers());
    let (permit, input) = match admit(&app, req, ScrapeInput::valid).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let caller = match app.search.engines.caller_engines(keys) {
        Ok(caller) => caller,
        Err(code) => return problem(StatusCode::BAD_REQUEST, code),
    };

    let options = ScrapeOptions {
        formats: input
            .formats
            .clone()
            .unwrap_or_else(|| vec![OutputFormat::Markdown]),
        extract: ExtractOptions {
            only_main_content: input.only_main_content,
            include_tags: input.include_tags.clone(),
            exclude_tags: input.exclude_tags.clone(),
        },
        render: input.render,
        wait_for_ms: input.wait_for,
        wait_for_selector: input
            .wait_for_selector
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        scroll_steps: input.scroll_steps.unwrap_or(0),
        actions: input.actions.clone(),
        cache_max_age: Duration::from_secs(input.max_age.unwrap_or(300)),
        max_tokens: input.max_tokens,
        chunk_tokens: input.chunk_tokens,
        focus_query: input
            .focus_query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        max_pages: input.max_pages,
    };

    // Single URL mode -> returns `{ "data": ScrapedPage }` directly (Firecrawl style).
    if let Some(url) = input.url {
        let _permit = permit;
        let Ok(page_permit) = app.search.page_slots.clone().acquire_owned().await else {
            return problem(StatusCode::SERVICE_UNAVAILABLE, "search_capacity");
        };
        return match pages::scrape(url.clone(), &options, page_permit, deadline).await {
            Ok(page) => Json(json!({ "data": page })).into_response(),
            Err(err) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "url": url, "error": err.code() })),
            )
                .into_response(),
        };
    }

    // Batch URLs or Search -> Scrape mode
    let urls = match resolve_urls(
        &app,
        input.urls,
        input.query,
        input.language,
        input.limit,
        &caller,
    )
    .await
    {
        Ok(u) => u,
        Err(resp) => return resp,
    };

    if input.stream {
        let stream = async_stream::stream! {
            let _permit = permit;
            let mut iter = urls.into_iter();
            let mut in_flight = FuturesUnordered::new();
            for _ in 0..6 {
                if let Some(url) = iter.next() {
                    in_flight.push(scrape_stream_one(
                        app.search.page_slots.clone(),
                        url,
                        options.clone(),
                        deadline,
                    ));
                }
            }
            while let Some((url, result)) = in_flight.next().await {
                match result {
                    Ok(page) => {
                        yield Ok::<Event, Infallible>(
                            Event::default().data(json!({ "type": "page", "data": page }).to_string())
                        );
                    }
                    Err(err) => {
                        yield Ok::<Event, Infallible>(
                            Event::default().data(
                                json!({ "type": "error", "data": ScrapeErrorEntry { url, error: err.code() } }).to_string()
                            )
                        );
                    }
                }
                if let Some(url) = iter.next() {
                    in_flight.push(scrape_stream_one(
                        app.search.page_slots.clone(),
                        url,
                        options.clone(),
                        deadline,
                    ));
                }
            }
            yield Ok::<Event, Infallible>(Event::default().data(json!({ "type": "done" }).to_string()));
        };
        return Sse::new(stream)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
            .into_response();
    }

    let _permit = permit;
    let (data, errors) = scrape_many(&app, urls, &options, deadline).await;
    let (status, error) = if data.is_empty() {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("no_readable_sources"),
        )
    } else {
        (StatusCode::OK, None)
    };
    (
        status,
        Json(ScrapeBatchOutput {
            data,
            errors,
            error,
        }),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// POST /api/extract
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExtractInput {
    url: Option<Url>,
    urls: Option<Vec<Url>>,
    query: Option<String>,
    language: Option<Language>,
    limit: Option<usize>,
    prompt: Option<String>,
    schema: Option<Value>,
    #[serde(default = "default_true")]
    only_main_content: bool,
    #[serde(default)]
    render: RenderMode,
    wait_for: Option<u64>,
    wait_for_selector: Option<String>,
    scroll_steps: Option<u8>,
    #[serde(default)]
    actions: Vec<pages::PageAction>,
}

impl ExtractInput {
    fn valid(&self) -> bool {
        let mode_count = usize::from(self.url.is_some())
            + usize::from(self.urls.is_some())
            + usize::from(self.query.is_some());
        if mode_count != 1 {
            return false;
        }
        if self.prompt.as_deref().is_none_or(|p| p.trim().is_empty()) && self.schema.is_none() {
            return false;
        }
        if let Some(p) = &self.prompt
            && p.chars().count() > 8000
        {
            return false;
        }
        if let Some(sel) = &self.wait_for_selector
            && !pages::valid_wait_selector(sel)
        {
            return false;
        }
        if let Some(steps) = self.scroll_steps
            && steps > 10
        {
            return false;
        }
        if !pages::valid_actions(&self.actions) {
            return false;
        }
        if let Some(u) = &self.url {
            return pages::public_url(u.clone()).is_ok();
        }
        if let Some(urls) = &self.urls {
            return !urls.is_empty()
                && urls.len() <= 20
                && urls.iter().all(|u| pages::public_url(u.clone()).is_ok());
        }
        if let Some(q) = &self.query {
            return !q.trim().is_empty()
                && q.chars().count() <= 600
                && q.split_whitespace().count() <= 75;
        }
        false
    }
}

pub async fn extract_handle(State(app): State<Arc<App>>, req: Request<Body>) -> Response {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let keys = CallerKeys::read(req.headers());
    let (_permit, input) = match admit(&app, req, ExtractInput::valid).await {
        Ok(admitted) => admitted,
        Err(response) => return response,
    };
    let caller = match app.search.engines.caller_engines(keys) {
        Ok(caller) => caller,
        Err(code) => return problem(StatusCode::BAD_REQUEST, code),
    };

    let Some(model) = app.search.model.as_ref() else {
        return problem(
            Failure::ModelNotConfigured.status(),
            Failure::ModelNotConfigured.code(),
        );
    };

    let urls = if let Some(u) = input.url {
        vec![u]
    } else {
        match resolve_urls(
            &app,
            input.urls,
            input.query,
            input.language,
            input.limit.or(Some(5)),
            &caller,
        )
        .await
        {
            Ok(u) => u,
            Err(resp) => return resp,
        }
    };

    let options = ScrapeOptions {
        formats: vec![OutputFormat::Markdown],
        extract: ExtractOptions {
            only_main_content: input.only_main_content,
            include_tags: Vec::new(),
            exclude_tags: Vec::new(),
        },
        render: input.render,
        wait_for_ms: input.wait_for,
        wait_for_selector: input
            .wait_for_selector
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        scroll_steps: input.scroll_steps.unwrap_or(0),
        actions: input.actions,
        cache_max_age: Duration::from_secs(5 * 60),
        ..ScrapeOptions::default()
    };

    let (pages_data, errors) = scrape_many(&app, urls, &options, deadline).await;
    if pages_data.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "no_readable_sources",
                "errors": errors,
            })),
        )
            .into_response();
    }

    let sources_payload: Vec<Value> = pages_data
        .iter()
        .map(|p| {
            json!({
                "url": p.url,
                "title": p.title,
                "markdown": truncate(p.markdown.as_deref().unwrap_or(""), 12_000),
            })
        })
        .collect();

    let system = format!(
        "You are a precise web data extractor. Extract ONLY facts grounded in the provided pages. \
         Return valid JSON matching the requested schema or instructions. Do not invent values; use null when absent.{}",
        input
            .prompt
            .as_deref()
            .map(|p| format!("\n\nExtraction instructions:\n{p}"))
            .unwrap_or_default()
    );
    let messages = Message::exchange(system, json!({ "pages": sources_payload }));
    let schema_check = input.schema.clone();
    let schema_arg = input.schema.map(|s| ("extraction", s));

    let first = tokio::time::timeout_at(
        deadline,
        model.complete(&messages, 2048, schema_arg.clone()),
    )
    .await
    .unwrap_or(Err(Failure::Deadline));

    let raw = match first {
        Ok(raw) => raw,
        Err(failure) => return problem(failure.status(), failure.code()),
    };

    let mut parsed_data = serde_json::from_str::<Value>(&raw);
    if let Some(ref schema) = schema_check {
        let validation_err = match &parsed_data {
            Ok(val) => validate_json_schema(val, schema).err(),
            Err(e) => Some(format!("invalid JSON: {e}")),
        };
        if let Some(err_msg) = validation_err
            && Instant::now() + Duration::from_secs(3) < deadline
        {
            let retry_messages = Message::corrected(
                &messages,
                &format!(
                    "Your previous output failed JSON schema validation ({err_msg}). \
                     Return ONLY valid JSON strictly matching the requested schema."
                ),
            );
            if let Ok(Ok(retry_raw)) =
                tokio::time::timeout_at(deadline, model.complete(&retry_messages, 2048, schema_arg))
                    .await
                && let Ok(retry_val) = serde_json::from_str::<Value>(&retry_raw)
                && validate_json_schema(&retry_val, schema).is_ok()
            {
                parsed_data = Ok(retry_val);
            }
        }
    }

    let data = parsed_data.unwrap_or(Value::String(raw));
    let sources: Vec<Url> = pages_data.into_iter().map(|p| p.url).collect();
    Json(json!({
        "data": data,
        "sources": sources,
        "errors": errors,
    }))
    .into_response()
}

/// Validates a JSON value against a lightweight subset of JSON Schema
/// (`type`, `required`, `properties`, `items`, `enum`) to catch schema drift
/// in LLM extraction outputs without external crate dependencies.
pub(crate) fn validate_json_schema(value: &Value, schema: &Value) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array)
        && !enum_vals.iter().any(|allowed| allowed == value)
    {
        return Err("value not in enum".to_owned());
    }
    if let Some(expected_type) = obj.get("type") {
        let matches_type = |t: &str| match t {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.is_i64() || value.is_u64(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => true,
        };
        let ok = match expected_type {
            Value::String(t) => matches_type(t),
            Value::Array(list) => list.iter().filter_map(Value::as_str).any(matches_type),
            _ => true,
        };
        if !ok {
            return Err(format!("type mismatch: expected {expected_type}"));
        }
    }
    if let Some(map) = value.as_object() {
        if let Some(required) = obj.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(key) {
                    return Err(format!("missing required property '{key}'"));
                }
            }
        }
        if let Some(props) = obj.get("properties").and_then(Value::as_object) {
            for (k, prop_schema) in props {
                if let Some(v) = map.get(k) {
                    validate_json_schema(v, prop_schema)
                        .map_err(|e| format!("property '{k}': {e}"))?;
                }
            }
        }
    }
    if let Some(items) = value.as_array()
        && let Some(item_schema) = obj.get("items")
    {
        for (idx, item) in items.iter().enumerate() {
            validate_json_schema(item, item_schema).map_err(|e| format!("item[{idx}]: {e}"))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared Helpers
// ---------------------------------------------------------------------------

async fn resolve_urls(
    app: &App,
    urls: Option<Vec<Url>>,
    query: Option<String>,
    language: Option<Language>,
    limit: Option<usize>,
    caller: &CallerEngines,
) -> Result<Vec<Url>, Response> {
    let raw = if let Some(urls) = urls {
        urls
    } else if let Some(q) = query {
        let count = limit.unwrap_or(RESULTS_PER_QUERY).min(RESULTS_PER_QUERY);
        let (text, removed) = privacy::scrub_verbatim(&q);
        if !removed.is_empty()
            && !text
                .split_whitespace()
                .any(|w| w.chars().filter(|c| c.is_alphanumeric()).count() >= 3)
        {
            return Err(problem(
                Failure::QueryWithheld.status(),
                Failure::QueryWithheld.code(),
            ));
        }
        let query = Query {
            language: language.unwrap_or_else(|| query_language(&text)),
            text,
        };
        let (hits, failure, _) = app
            .search
            .discover(
                &[query],
                SearchOptions {
                    count,
                    spellcheck: false,
                },
                caller,
            )
            .await;
        if let Some(failure) = failure {
            return Err(problem(failure.status(), failure.code()));
        }
        hits.into_iter().map(|hit| hit.url).collect()
    } else {
        vec![]
    };

    let cap = limit.unwrap_or(MAX_BATCH_URLS);
    let mut seen = HashSet::new();
    Ok(raw
        .into_iter()
        .filter_map(|u| pages::public_url(u).ok())
        .filter(|u| seen.insert(u.clone()))
        .take(cap)
        .collect())
}

async fn scrape_many(
    app: &App,
    urls: Vec<Url>,
    options: &ScrapeOptions,
    deadline: Instant,
) -> (Vec<ScrapedPage>, Vec<ScrapeErrorEntry>) {
    let mut jobs = stream::iter(urls)
        .map(|url| {
            let slots = app.search.page_slots.clone();
            let opts = options.clone();
            async move {
                let result = tokio::time::timeout_at(deadline, async {
                    let permit = slots
                        .acquire_owned()
                        .await
                        .expect("page semaphore remains open");
                    pages::scrape(url.clone(), &opts, permit, deadline).await
                })
                .await
                .unwrap_or(Err(pages::PageError::Timeout));
                (url, result)
            }
        })
        .buffered(6);

    let mut data = Vec::new();
    let mut errors = Vec::new();
    while let Some((url, result)) = jobs.next().await {
        match result {
            Ok(page) => data.push(page),
            Err(err) => errors.push(ScrapeErrorEntry {
                url,
                error: err.code(),
            }),
        }
    }
    (data, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_schema_validator_checks_types_required_properties_items_and_enums() {
        let schema = json!({
            "type": "object",
            "required": ["name", "tier", "prices"],
            "properties": {
                "name": { "type": "string" },
                "tier": { "type": "string", "enum": ["free", "pro", "enterprise"] },
                "seats": { "type": ["integer", "null"] },
                "prices": {
                    "type": "array",
                    "items": { "type": "number" }
                }
            }
        });

        let ok_val = json!({
            "name": "Acme",
            "tier": "pro",
            "seats": null,
            "prices": [0, 29.5]
        });
        assert!(validate_json_schema(&ok_val, &schema).is_ok());

        // Missing required key
        let missing = json!({ "name": "Acme", "tier": "pro" });
        assert!(validate_json_schema(&missing, &schema).is_err());

        // Bad enum value
        let bad_enum = json!({ "name": "Acme", "tier": "platinum", "prices": [10] });
        assert!(validate_json_schema(&bad_enum, &schema).is_err());

        // Bad array item type
        let bad_item = json!({ "name": "Acme", "tier": "free", "prices": ["ten"] });
        assert!(validate_json_schema(&bad_item, &schema).is_err());
    }
}
