use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use url::Url;

mod providers;
mod router;
pub use providers::{CallerKeys, configure_engines};
#[cfg(test)]
use providers::{
    HtmlEngine as Kind, ddg_locale, extract_rfc_number, parse_arxiv_xml, parse_crossref_json,
    parse_gdelt_json, parse_github_json, parse_hackernews_json, parse_ietf_json, parse_mdn_json,
    parse_openalex_json, parse_pubmed_esearch_json, parse_pubmed_esummary_json, parse_rss_or_atom,
    parse_search_html, parse_searxng_json, parse_stackexchange_json, query_has_academic_intent,
    query_has_biomed_intent, query_has_ietf_intent, query_has_news_intent, query_has_repo_intent,
    query_has_tech_intent, query_has_web_intent, rank_feed_items, site_filter_allows,
    translate_specialist_query,
};

pub const RESULTS_PER_QUERY: usize = 20;
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const CACHE_ENTRIES: usize = 512;
const DISK_CACHE_MAX_DISCOVERY: usize = 1024;
/// Once a primary web engine returns hits in parallel fuse mode, give slower
/// engines a short grace window to contribute consensus votes before fusing.
const FUSE_GRACE_WINDOW: Duration = Duration::from_millis(600);
/// If only secondary/specialized engines have replied while a primary web
/// engine is still in flight, wait a bit longer so primary results aren't cut off.
const FUSE_PRIMARY_GRACE_WINDOW: Duration = Duration::from_millis(1400);
/// Reciprocal Rank Fusion smoothing constant tuned for top-20 web results.
const RRF_K: f64 = 20.0;

#[derive(Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub url: Url,
    /// Discovery data only: used to choose which pages to read, never cited.
    pub title: String,
    pub description: String,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    De,
    Fr,
    It,
    En,
}

#[derive(Deserialize, Serialize)]
pub struct Query {
    pub text: String,
    pub language: Language,
}

#[derive(Clone, Copy, Debug)]
pub enum DiscoveryError {
    RateLimited(Duration),
    Unavailable,
    NotConfigured,
}

pub type DiscoveryFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<Candidate>, DiscoveryError>> + Send + 'a>>;

#[derive(Clone, Copy, Hash, Eq, PartialEq)]
pub struct SearchOptions {
    pub count: usize,
    pub spellcheck: bool,
}

pub trait SearchEngine: Send + Sync {
    fn name(&self) -> &'static str;
    fn weight(&self) -> f64 {
        1.0
    }
    fn query_weight(&self, _query: &Query) -> f64 {
        self.weight()
    }
    fn is_primary(&self) -> bool {
        self.weight() >= 1.0
    }
    /// General web search, as opposed to a specialist source such as
    /// Wikipedia or PubMed that adds results only for matching queries.
    fn general_web(&self) -> bool {
        true
    }
    fn supports_query(&self, _query: &Query) -> bool {
        true
    }
    fn spacing(&self) -> Duration {
        Duration::ZERO
    }
    fn search<'a>(&'a self, query: &'a Query, options: SearchOptions) -> DiscoveryFuture<'a>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveryMode {
    Rotate,
    Fuse,
}

/// Query, language, options and the caller-keyed engine set. Caller engines
/// change which engines answer, so their results are cached separately.
type CacheKey = (String, Language, SearchOptions, String);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineMetricSnapshot {
    pub name: &'static str,
    pub primary: bool,
    pub requests: u64,
    pub hits: u64,
    pub empty: u64,
    pub errors: u64,
    pub rate_limits: u64,
    pub latency_ms_sum: u64,
    pub cooldown_remaining_secs: u64,
}

#[derive(Serialize, Deserialize)]
struct DiskDiscoveryEntry {
    key: String,
    stored_unix_secs: u64,
    candidates: Vec<Candidate>,
}

fn cache_key_string(key: &CacheKey) -> String {
    let lang = match key.1 {
        Language::De => "de",
        Language::Fr => "fr",
        Language::It => "it",
        Language::En => "en",
    };
    let base = format!("{}|{}|{}|{}", key.0, lang, key.2.count, key.2.spellcheck);
    if key.3.is_empty() {
        base
    } else {
        format!("{base}|{}", key.3)
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn prune_discovery_dir(dir: &Path, max_files: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.ends_with(".json") && !n.ends_with(".tmp"))
        })
        .filter_map(|e| {
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((e.path(), mtime))
        })
        .collect();
    if files.len() > max_files {
        files.sort_by_key(|(_, m)| *m);
        let remove_n = files.len().saturating_sub(max_files) + (max_files / 8).max(1);
        for (path, _) in files.into_iter().take(remove_n) {
            let _ = std::fs::remove_file(path);
        }
    }
}

struct Slot {
    engine: Box<dyn SearchEngine>,
    cooldown: Mutex<Option<Instant>>,
    next_request: tokio::sync::Mutex<tokio::time::Instant>,
    requests: AtomicU64,
    hits: AtomicU64,
    empty: AtomicU64,
    errors: AtomicU64,
    rate_limits: AtomicU64,
    latency_ms_sum: AtomicU64,
}

impl Slot {
    fn new(engine: Box<dyn SearchEngine>) -> Self {
        Self {
            engine,
            cooldown: Mutex::new(None),
            next_request: tokio::sync::Mutex::new(tokio::time::Instant::now()),
            requests: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            empty: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            rate_limits: AtomicU64::new(0),
            latency_ms_sum: AtomicU64::new(0),
        }
    }

    fn record_call(&self, elapsed: Duration, result: &Result<Vec<Candidate>, DiscoveryError>) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        self.latency_ms_sum.fetch_add(ms, Ordering::Relaxed);
        match result {
            Ok(list) if list.is_empty() => {
                self.empty.fetch_add(1, Ordering::Relaxed);
            }
            Ok(list) => {
                self.hits.fetch_add(list.len() as u64, Ordering::Relaxed);
            }
            Err(DiscoveryError::RateLimited(_)) => {
                self.rate_limits.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn snapshot(&self) -> EngineMetricSnapshot {
        let cooldown_remaining_secs = self
            .cooldown
            .lock()
            .ok()
            .and_then(|g| *g)
            .and_then(|until| until.checked_duration_since(Instant::now()))
            .map_or(0, |d| d.as_secs());
        EngineMetricSnapshot {
            name: self.engine.name(),
            primary: self.engine.is_primary(),
            requests: self.requests.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            empty: self.empty.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            rate_limits: self.rate_limits.load(Ordering::Relaxed),
            latency_ms_sum: self.latency_ms_sum.load(Ordering::Relaxed),
            cooldown_remaining_secs,
        }
    }

    fn check_cooldown(&self) -> Result<(), DiscoveryError> {
        match self
            .cooldown
            .lock()
            .expect("engine cooldown")
            .and_then(|until| until.checked_duration_since(Instant::now()))
        {
            Some(wait) => Err(DiscoveryError::RateLimited(wait)),
            None => Ok(()),
        }
    }

    fn record_rate_limit(&self, wait: Duration) {
        let mut cooldown = self.cooldown.lock().expect("engine cooldown");
        let until = Instant::now() + wait;
        *cooldown = Some(cooldown.map_or(until, |prior| prior.max(until)));
    }

    async fn ready(&self) -> Result<(), DiscoveryError> {
        self.check_cooldown()?;
        let spacing = self.engine.spacing();
        if spacing.is_zero() {
            return Ok(());
        }
        // A short queue allows one planner's queries to share a paced engine.
        // Recheck after waiting: an earlier request may have received a 429.
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut next = self.next_request.lock().await;
            tokio::time::sleep_until(*next).await;
            self.check_cooldown()?;
            *next = tokio::time::Instant::now() + spacing;
            Ok(())
        })
        .await
        .unwrap_or(Err(DiscoveryError::Unavailable))
    }
}

/// Web search engines built from credentials the caller sent with one
/// request. They stand in for every configured general web engine, while
/// configured specialist engines keep contributing to matching queries.
/// Their cooldown lasts only for the request, so a caller's rate limit never
/// pauses the shared engines.
#[derive(Default)]
pub struct CallerEngines {
    slots: Vec<Slot>,
    /// Sorted engine names; empty when the caller sent no credentials.
    signature: String,
}

impl CallerEngines {
    fn replaces(&self, slot: &Slot) -> bool {
        !self.slots.is_empty() && slot.engine.general_web()
    }
}

pub struct EnginePool {
    slots: Vec<Slot>,
    /// Builds engines from caller-supplied credentials. Absent in tests.
    keyed: Option<providers::KeyedEngines>,
    mode: DiscoveryMode,
    next: AtomicUsize,
    cache: Mutex<HashMap<CacheKey, (Instant, Vec<Candidate>)>>,
    disk_dir: Mutex<Option<PathBuf>>,
    cache_hits_mem: AtomicU64,
    cache_hits_disk: AtomicU64,
    cache_misses: AtomicU64,
}

impl EnginePool {
    #[cfg(test)]
    fn new(engines: Vec<Box<dyn SearchEngine>>) -> Self {
        Self::with_mode(engines, DiscoveryMode::Rotate)
    }

    fn with_mode(engines: Vec<Box<dyn SearchEngine>>, mode: DiscoveryMode) -> Self {
        Self {
            slots: engines.into_iter().map(Slot::new).collect(),
            keyed: None,
            mode,
            next: AtomicUsize::new(0),
            cache: Mutex::new(HashMap::new()),
            disk_dir: Mutex::new(None),
            cache_hits_mem: AtomicU64::new(0),
            cache_hits_disk: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
        }
    }

    pub fn set_state_dir(&self, state_dir: Option<PathBuf>) {
        let dir = state_dir.and_then(|root| {
            let sub = root.join("cache").join("discovery");
            std::fs::create_dir_all(&sub).ok().map(|()| sub)
        });
        if let Ok(mut guard) = self.disk_dir.lock() {
            *guard = dir;
        }
    }

    /// Checks the credentials a caller sent and builds request-scoped engines
    /// from them. Call only after the request is authenticated.
    pub fn caller_engines(&self, keys: CallerKeys) -> Result<CallerEngines, &'static str> {
        let engines = match &self.keyed {
            Some(keyed) => keyed.build(keys)?,
            None if keys.is_empty() => vec![],
            None => return Err("invalid_search_credentials"),
        };
        let mut names: Vec<_> = engines.iter().map(|engine| engine.name()).collect();
        names.sort_unstable();
        Ok(CallerEngines {
            slots: engines.into_iter().map(Slot::new).collect(),
            signature: names.join(","),
        })
    }

    pub fn engine_metrics(&self) -> Vec<EngineMetricSnapshot> {
        self.slots.iter().map(Slot::snapshot).collect()
    }

    pub fn cache_stats(&self) -> (u64, u64, u64, usize) {
        let mem_entries = self.cache.lock().map_or(0, |c| c.len());
        (
            self.cache_hits_mem.load(Ordering::Relaxed),
            self.cache_hits_disk.load(Ordering::Relaxed),
            self.cache_misses.load(Ordering::Relaxed),
            mem_entries,
        )
    }

    pub fn mode_name(&self) -> &'static str {
        match self.mode {
            DiscoveryMode::Fuse => "fuse",
            DiscoveryMode::Rotate => "rotate",
        }
    }

    fn disk_load(&self, key: &CacheKey) -> Option<(Duration, Vec<Candidate>)> {
        let dir = self.disk_dir.lock().ok()?.clone()?;
        let key_str = cache_key_string(key);
        let path = dir.join(format!(
            "{}.json",
            crate::politeness::cache_filename_hash(&key_str)
        ));
        let raw = std::fs::read(&path).ok()?;
        let entry: DiskDiscoveryEntry = serde_json::from_slice(&raw).ok()?;
        if entry.key != key_str {
            return None;
        }
        let age = Duration::from_secs(unix_now_secs().saturating_sub(entry.stored_unix_secs));
        if age >= CACHE_TTL {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some((age, entry.candidates))
    }

    fn disk_store(&self, key: &CacheKey, candidates: &[Candidate]) {
        let Some(dir) = self.disk_dir.lock().ok().and_then(|g| g.clone()) else {
            return;
        };
        let key_str = cache_key_string(key);
        let entry = DiskDiscoveryEntry {
            key: key_str.clone(),
            stored_unix_secs: unix_now_secs(),
            candidates: candidates.to_vec(),
        };
        let Ok(bytes) = serde_json::to_vec(&entry) else {
            return;
        };
        let hash = crate::politeness::cache_filename_hash(&key_str);
        let target = dir.join(format!("{hash}.json"));
        let tmp = dir.join(format!("{hash}.json.tmp"));
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &target);
            prune_discovery_dir(&dir, DISK_CACHE_MAX_DISCOVERY);
        }
    }

    fn cached(&self, key: &CacheKey) -> Option<Vec<Candidate>> {
        if let Ok(cache) = self.cache.lock()
            && let Some((stored, candidates)) = cache.get(key)
            && stored.elapsed() < CACHE_TTL
        {
            self.cache_hits_mem.fetch_add(1, Ordering::Relaxed);
            return Some(candidates.clone());
        }
        if let Some((age, candidates)) = self.disk_load(key) {
            if let Ok(mut cache) = self.cache.lock() {
                let stored = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
                cache.insert(key.clone(), (stored, candidates.clone()));
            }
            self.cache_hits_disk.fetch_add(1, Ordering::Relaxed);
            return Some(candidates);
        }
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    fn store(&self, key: CacheKey, candidates: &[Candidate]) {
        self.disk_store(&key, candidates);
        let Ok(mut cache) = self.cache.lock() else {
            return;
        };
        cache.retain(|_, (stored, _)| stored.elapsed() < CACHE_TTL);
        if cache.len() >= CACHE_ENTRIES
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (stored, _))| *stored)
                .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
        }
        cache.insert(key, (Instant::now(), candidates.to_vec()));
    }

    /// Looks up candidates using either parallel multi-engine fan-out with RRF
    /// consensus fusion (`DiscoveryMode::Fuse`) or single-engine rotation
    /// (`DiscoveryMode::Rotate`).
    pub async fn lookup(
        &self,
        query: &Query,
        options: SearchOptions,
        caller: &CallerEngines,
        retries: &AtomicUsize,
    ) -> Result<Vec<Candidate>, DiscoveryError> {
        let key = (
            query.text.clone(),
            query.language,
            options,
            caller.signature.clone(),
        );
        static FLIGHTS: std::sync::OnceLock<crate::cache::Cache<()>> = std::sync::OnceLock::new();
        let flight_key = serde_json::to_string(&(
            &query.text,
            query.language,
            options.count,
            options.spellcheck,
            &caller.signature,
        ))
        .map_err(|_| DiscoveryError::Unavailable)?;
        let _flight = FLIGHTS
            .get_or_init(|| crate::cache::Cache::new(1, 1))
            .flight(
                &flight_key,
                tokio::time::Instant::now() + Duration::from_secs(20),
            )
            .await
            .map_err(|_| DiscoveryError::Unavailable)?;
        if let Some(hits) = self.cached(&key) {
            tracing::info!(stage = "discovery_cache", hit = true);
            return Ok(hits);
        }
        // Caller engines go first, so rotation tries the caller's own
        // credentials before the shared engines.
        let mut engines: Vec<&Slot> = caller.slots.iter().collect();
        let shared: Vec<&Slot> = self.slots.iter().filter(|s| !caller.replaces(s)).collect();
        let fuse = self.mode == DiscoveryMode::Fuse && engines.len() + shared.len() > 1;
        let start = if fuse || shared.is_empty() {
            0
        } else {
            self.next.fetch_add(1, Ordering::Relaxed) % shared.len()
        };
        engines.extend(&shared[start..]);
        engines.extend(&shared[..start]);
        if engines.is_empty() {
            return Err(DiscoveryError::NotConfigured);
        }
        if fuse {
            return self.lookup_fused(key, query, options, &engines).await;
        }
        self.lookup_rotating(key, query, options, &engines, retries)
            .await
    }

    async fn lookup_rotating(
        &self,
        key: CacheKey,
        query: &Query,
        options: SearchOptions,
        engines: &[&Slot],
        retries: &AtomicUsize,
    ) -> Result<Vec<Candidate>, DiscoveryError> {
        let mut attempted = false;
        let mut empty = false;
        let mut unavailable = false;
        let mut limited = Duration::ZERO;
        for slot in engines {
            if !slot.engine.supports_query(query) {
                continue;
            }
            if let Err(error) = slot.ready().await {
                match error {
                    DiscoveryError::RateLimited(wait) => limited = limited.max(wait),
                    _ => unavailable = true,
                }
                continue;
            }
            if attempted
                && retries
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                    .is_err()
            {
                break;
            }
            attempted = true;
            let now = Instant::now();
            let result = slot.engine.search(query, options).await;
            let elapsed = now.elapsed();
            slot.record_call(elapsed, &result);
            tracing::info!(
                stage = "search_engine",
                engine = slot.engine.name(),
                elapsed_ms = elapsed.as_millis() as u64,
                candidates = result.as_ref().map_or(0, Vec::len),
                error = ?result.as_ref().err()
            );
            match result {
                Ok(hits) if hits.is_empty() => empty = true,
                Ok(hits) => {
                    self.store(key, &hits);
                    return Ok(hits);
                }
                Err(DiscoveryError::RateLimited(wait)) => {
                    slot.record_rate_limit(wait);
                    limited = limited.max(wait);
                }
                Err(_) => unavailable = true,
            }
        }
        if empty {
            Ok(vec![])
        } else if unavailable {
            Err(DiscoveryError::Unavailable)
        } else {
            Err(DiscoveryError::RateLimited(limited))
        }
    }

    async fn lookup_fused(
        &self,
        key: CacheKey,
        query: &Query,
        options: SearchOptions,
        engines: &[&Slot],
    ) -> Result<Vec<Candidate>, DiscoveryError> {
        let mut eligible: Vec<usize> = engines
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.engine.supports_query(query))
            .map(|(idx, _)| idx)
            .collect();
        if eligible.is_empty() {
            eligible = (0..engines.len()).collect();
        }

        let primary_expected = eligible.iter().any(|&idx| engines[idx].engine.is_primary());
        let mut primary_answered = false;
        let mut empty = false;
        let mut unavailable = false;
        let mut limited = Duration::ZERO;
        let mut primary_in_flight = 0usize;
        let mut in_flight = FuturesUnordered::new();

        for idx in eligible {
            let slot = engines[idx];
            if let Err(DiscoveryError::RateLimited(wait)) = slot.check_cooldown() {
                limited = limited.max(wait);
                continue;
            }
            if slot.engine.is_primary() {
                primary_in_flight += 1;
            }
            in_flight.push(async move {
                if let Err(err) = slot.ready().await {
                    return (idx, Err(err));
                }
                let now = Instant::now();
                let result = slot.engine.search(query, options).await;
                let elapsed = now.elapsed();
                slot.record_call(elapsed, &result);
                tracing::info!(
                    stage = "search_engine",
                    engine = slot.engine.name(),
                    elapsed_ms = elapsed.as_millis() as u64,
                    candidates = result.as_ref().map_or(0, Vec::len),
                    error = ?result.as_ref().err()
                );
                (idx, result)
            });
        }

        let mut batches: Vec<(f64, Vec<Candidate>)> = Vec::new();
        let mut grace_deadline: Option<tokio::time::Instant> = None;

        while !in_flight.is_empty() {
            let next_item = match grace_deadline {
                Some(deadline) => match tokio::time::timeout_at(deadline, in_flight.next()).await {
                    Ok(item) => item,
                    Err(_) => break,
                },
                None => in_flight.next().await,
            };
            let Some((idx, result)) = next_item else {
                break;
            };
            let slot = engines[idx];
            let was_primary = slot.engine.is_primary();
            if was_primary {
                primary_in_flight = primary_in_flight.saturating_sub(1);
                primary_answered |= result.is_ok();
            }
            match result {
                Ok(hits) if hits.is_empty() => empty = true,
                Ok(hits) => {
                    batches.push((slot.engine.query_weight(query), hits));
                    let now = tokio::time::Instant::now();
                    let target = if primary_in_flight > 0 && !was_primary {
                        now + FUSE_PRIMARY_GRACE_WINDOW
                    } else {
                        now + FUSE_GRACE_WINDOW
                    };
                    grace_deadline = Some(match grace_deadline {
                        Some(existing) if was_primary || primary_in_flight == 0 => {
                            existing.min(now + FUSE_GRACE_WINDOW)
                        }
                        Some(existing) => existing,
                        None => target,
                    });
                }
                Err(DiscoveryError::RateLimited(wait)) => {
                    slot.record_rate_limit(wait);
                    limited = limited.max(wait);
                }
                Err(_) => unavailable = true,
            }
            // If all remaining primary engines failed/finished after a secondary
            // already supplied hits, tighten the grace window immediately.
            if primary_in_flight == 0 && !batches.is_empty() {
                let tight = tokio::time::Instant::now() + FUSE_GRACE_WINDOW;
                grace_deadline = Some(grace_deadline.map_or(tight, |d| d.min(tight)));
            }
        }

        if !batches.is_empty() {
            let fused = fuse_candidates(batches, options.count);
            // Results without any main web engine are better than none, but the
            // next request should ask the main engines again.
            if primary_answered || !primary_expected {
                self.store(key, &fused);
            } else {
                tracing::info!(stage = "discovery_cache", stored = false);
            }
            return Ok(fused);
        }
        if empty {
            Ok(vec![])
        } else if unavailable {
            Err(DiscoveryError::Unavailable)
        } else {
            Err(DiscoveryError::RateLimited(limited))
        }
    }
}

/// Merges candidate lists from multiple engines using weighted Reciprocal Rank
/// Fusion with a cross-engine consensus bonus, preserving the cleanest URL and
/// richest title/description across agreeing engines.
fn fuse_candidates(batches: Vec<(f64, Vec<Candidate>)>, count: usize) -> Vec<Candidate> {
    struct Entry {
        first_seen: usize,
        rrf_score: f64,
        engine_count: usize,
        candidate: Candidate,
    }

    let mut merged: HashMap<String, Entry> = HashMap::new();
    let mut seq = 0usize;

    for (weight, hits) in batches {
        let mut seen_in_engine = HashSet::new();
        for (rank, cand) in hits.into_iter().enumerate() {
            let key = canonical_fusion_key(&cand.url);
            if !seen_in_engine.insert(key.clone()) {
                continue;
            }
            #[allow(clippy::cast_precision_loss)]
            let contrib = weight / (RRF_K + (rank as f64) + 1.0);
            match merged.get_mut(&key) {
                Some(entry) => {
                    entry.rrf_score += contrib;
                    entry.engine_count += 1;
                    // Prefer the cleaner URL (e.g. without tracking params or HTTP -> HTTPS).
                    if cand.url.as_str().len() < entry.candidate.url.as_str().len()
                        || (cand.url.scheme() == "https" && entry.candidate.url.scheme() != "https")
                    {
                        entry.candidate.url = cand.url;
                    }
                    if cand.title.len() > entry.candidate.title.len() {
                        entry.candidate.title = cand.title;
                    }
                    if cand.description.len() > entry.candidate.description.len() {
                        entry.candidate.description = cand.description;
                    }
                }
                None => {
                    let first_seen = seq;
                    seq += 1;
                    merged.insert(
                        key,
                        Entry {
                            first_seen,
                            rrf_score: contrib,
                            engine_count: 1,
                            candidate: cand,
                        },
                    );
                }
            }
        }
    }

    let mut ranked: Vec<(f64, usize, Candidate)> = merged
        .into_values()
        .map(|entry| {
            #[allow(clippy::cast_precision_loss)]
            let consensus = 1.0 + 0.35 * (entry.engine_count.saturating_sub(1) as f64);
            (
                entry.rrf_score * consensus,
                entry.first_seen,
                entry.candidate,
            )
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().take(count).map(|(_, _, c)| c).collect()
}

fn canonical_fusion_key(url: &Url) -> String {
    let key = crate::selection::url_key(url);
    let key = key
        .strip_prefix("https://")
        .or_else(|| key.strip_prefix("http://"))
        .unwrap_or(&key);
    key.to_owned()
}

#[cfg(test)]
mod tests;
