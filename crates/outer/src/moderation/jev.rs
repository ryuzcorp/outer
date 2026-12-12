//! Jev classification through Cloudflare AI Gateway (spec §15.1).
//!
//! One [`JevClient::classify`] call fans a deploy's new chunk texts out as a
//! state object (`c0`, `c1`, …) with five questions per chunk, batched at
//! ~2k tokens of state and up to four batches in flight. Any failure after
//! the one retry (empty balance, gateway auth, 5xx, timeout, malformed
//! answer) is [`JevError::Unavailable`]: the gate fails closed and nothing
//! is cached or published. Secrets never appear in errors, logs or `Debug`.
//!
//! Exact repeats are classified once: within a call each distinct text is
//! sent a single time and its scores fan back out to every occurrence (in
//! input order); across calls on one client, validated scores are reused
//! from an in-memory cache keyed by the exact text plus the model, the
//! questions version and the caller scope (gate vs crawl). Failed batches
//! are never cached, and a call that loses any batch still returns
//! `Unavailable` — but batches that validated before the failure stay in
//! the cache, so a retry only re-sends the batches that failed.

use std::time::Duration;

use futures::stream::{self, StreamExt};

/// The Jev model served through AI Gateway.
pub const JEV_MODEL: &str = "typesafe/jev-1.14.0";
/// `https://api.cloudflare.com/client/v4`, overridable for tests.
const DEFAULT_API_BASE: &str = "https://api.cloudflare.com/client/v4";
/// Per-attempt request timeout in production (spec §15.1: 3 s + one retry).
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);
/// Tokens of chunk text per classify call, estimated as chars/4.
const MAX_STATE_TOKENS_PER_CALL: usize = 2000;
/// Chunks per classify call. Every chunk adds five questions, and Jev
/// refuses a call with too many (`max_tokens_exceeded`): measured live on
/// 2026-10-26, 256 short chunks pass and 320 fail whatever the text size.
/// Half the passing count leaves room for longer answers.
const MAX_CHUNKS_PER_CALL: usize = 128;
/// Classify calls in flight at once on one client. The semaphore is shared
/// by every clone, so the whole process classifies at most this often: the
/// pre-live gate ([`JevClient::classify`]) waits for a slot while the
/// after-live crawl ([`JevClient::classify_crawl`]) defers when none is free,
/// so crawls never starve a deploy-gate classification. Two slots let one
/// gate and one crawl (or two gates) overlap; the gate path is short (3 s
/// timeout plus one retry), so waiting is bounded.
pub const JEV_MAX_INFLIGHT: usize = 2;
/// Classify calls within one [`JevClient::classify`] in flight at once.
const MAX_PARALLEL_CALLS: usize = 4;
/// Version of the five questions in [`questions_for`]. Bumped whenever the
/// instructions or criteria change, so cached scores from an older wording
/// can never be reused under a newer one (the cache is per-process, but the
/// key keeps the invariant local and testable).
const QUESTIONS_VERSION: &str = "v1";
/// Bounds on the validated-score cache: at most this many distinct texts
/// and at most this many bytes of key text. Overflowing clears the cache
/// (a miss costs one re-classification; a wrong hit would cost correctness).
const MAX_CACHED_SCORES: usize = 4096;
const MAX_CACHED_BYTES: usize = 8 * 1024 * 1024;

/// Which caller a classification serves. Part of the dedup cache key: a
/// score earned by the after-live crawl is never silently reused as a
/// pre-live gate verdict, and vice versa.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ClassifyScope {
    Gate,
    Crawl,
}

impl ClassifyScope {
    fn as_str(self) -> &'static str {
        match self {
            ClassifyScope::Gate => "gate",
            ClassifyScope::Crawl => "crawl",
        }
    }
}

/// Identity of one reusable classification: the exact text under the pinned
/// model, one questions wording and one caller scope. No folding of any
/// kind — texts that differ by case or whitespace are different keys,
/// because Jev may judge them differently.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ScoreKey {
    model: &'static str,
    questions: &'static str,
    scope: &'static str,
    text: String,
}

impl ScoreKey {
    fn new(scope: ClassifyScope, text: &str) -> Self {
        Self {
            model: JEV_MODEL,
            questions: QUESTIONS_VERSION,
            scope: scope.as_str(),
            text: text.to_string(),
        }
    }
}

/// Validated Jev scores retained for reuse, bounded by entries and bytes.
/// Only fully validated batch answers are inserted (see
/// [`JevClient::classify_inner`]); a failed batch inserts nothing.
struct ScoreCache {
    map: std::collections::HashMap<ScoreKey, ChunkScores>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for ScoreCache {
    fn default() -> Self {
        Self {
            map: std::collections::HashMap::new(),
            bytes: 0,
            max_entries: MAX_CACHED_SCORES,
            max_bytes: MAX_CACHED_BYTES,
        }
    }
}

impl ScoreCache {
    fn get(&self, scope: ClassifyScope, text: &str) -> Option<ChunkScores> {
        self.map.get(&ScoreKey::new(scope, text)).copied()
    }

    fn insert(&mut self, scope: ClassifyScope, text: &str, scores: ChunkScores) {
        // A single text larger than the whole budget is never cached; it
        // still classified fine for this call, it just cannot be reused.
        if text.len() > self.max_bytes {
            return;
        }
        let key = ScoreKey::new(scope, text);
        if let Some(existing) = self.map.get_mut(&key) {
            *existing = scores;
            return;
        }
        if self.map.len() >= self.max_entries || self.bytes + text.len() > self.max_bytes {
            self.map.clear();
            self.bytes = 0;
        }
        self.bytes += text.len();
        self.map.insert(key, scores);
    }
}

/// Split `texts` into first-occurrence uniques plus, per input position,
/// which unique it is. Equality is on the exact string: no case or
/// whitespace folding, so a repeat is only ever a byte-identical repeat.
fn dedup_exact(texts: &[String]) -> (Vec<usize>, Vec<usize>) {
    let mut uniques: Vec<usize> = Vec::new();
    let mut occurrence: Vec<usize> = Vec::with_capacity(texts.len());
    let mut seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (i, text) in texts.iter().enumerate() {
        let slot = match seen.get(text.as_str()) {
            Some(&slot) => slot,
            None => {
                let slot = uniques.len();
                seen.insert(text.as_str(), slot);
                uniques.push(i);
                slot
            }
        };
        occurrence.push(slot);
    }
    (uniques, occurrence)
}

/// What the gate needs to reach Jev. Built once at boot from the config's
/// Cloudflare pair plus `OUTER_AI_GATEWAY`; tests point `api_base` at a
/// fake server on 127.0.0.1.
#[derive(Clone)]
pub struct JevConfig {
    pub api_base: String,
    pub account_id: String,
    pub api_token: String,
    pub gateway: String,
    pub timeout: Duration,
}

/// The token is a live credential: `Debug` names it, never its value,
/// mirroring [`JevClient`].
impl std::fmt::Debug for JevConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JevConfig")
            .field("api_base", &self.api_base)
            .field("account_id", &self.account_id)
            .field("api_token", &"<redacted>")
            .field("gateway", &self.gateway)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl JevConfig {
    pub fn new(account_id: String, api_token: String, gateway: String) -> Self {
        Self {
            api_base: DEFAULT_API_BASE.to_string(),
            account_id,
            api_token,
            gateway,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// Jev's scores for one chunk of text.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ChunkScores {
    /// Probability of strong profanity, obscene language or slurs.
    pub profanity: f32,
    /// Probability of sexual content involving minors.
    pub minors: f32,
    /// Probability of phishing or credential harvesting.
    pub phishing: f32,
    /// Overall severity, 0 (none) to 3 (severe).
    pub severity: f32,
    /// Probability of hate speech or harassment.
    pub hate: f32,
}

/// Jev couldn't classify: the caller fails closed. The message names the
/// cause (status, envelope code, timeout) and never carries secrets.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JevError {
    #[error("jev unavailable: {0}")]
    Unavailable(String),
}
/// What the crawl path got: either Jev's scores or a deferral. `Deferred`
/// means every classifier slot is held by a pre-live gate — the crawl skips
/// Jev this tick (heuristics still apply) and the next sweep retries.
#[derive(Debug)]
pub enum CrawlClassify {
    Done(Result<Vec<ChunkScores>, JevError>),
    Deferred,
}

/// Classifies chunk texts through AI Gateway. `Clone` shares the underlying
/// connection pool and the classifier slots: every clone contends on the
/// same gate-first semaphore.
#[derive(Clone)]
pub struct JevClient {
    config: JevConfig,
    client: reqwest::Client,
    slots: std::sync::Arc<tokio::sync::Semaphore>,
    cache: std::sync::Arc<std::sync::Mutex<ScoreCache>>,
}

impl std::fmt::Debug for JevClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JevClient")
            .field("api_base", &self.config.api_base)
            .field("account_id", &self.config.account_id)
            .field("api_token", &"<redacted>")
            .field("gateway", &self.config.gateway)
            .field("timeout", &self.config.timeout)
            .finish()
    }
}

impl JevClient {
    pub fn new(config: JevConfig) -> anyhow::Result<Self> {
        Self::new_with_slots(config, JEV_MAX_INFLIGHT)
    }

    /// One client with a custom slot count (tests: `0` defers every crawl,
    /// `1` with a held permit simulates a busy gate deterministically).
    pub fn new_with_slots(config: JevConfig, slots: usize) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(|e| anyhow::anyhow!("building the Jev client: {e:#}"))?;
        Ok(Self {
            config,
            client,
            slots: std::sync::Arc::new(tokio::sync::Semaphore::new(slots)),
            cache: std::sync::Arc::new(std::sync::Mutex::new(ScoreCache::default())),
        })
    }

    /// Hold one classifier slot (tests only): while the permit lives, a
    /// same-client [`JevClient::classify_crawl`] defers.
    #[cfg(test)]
    pub fn hold_slot(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.slots
            .clone()
            .try_acquire_owned()
            .expect("test holds a free classifier slot")
    }

    /// Classify every text, preserving order and one result per input
    /// occurrence. Empty input makes no calls. Exact repeats are sent to
    /// Jev once (see [`dedup_exact`]) and fan back out to each occurrence;
    /// scores validated earlier on this client are reused instead of being
    /// reclassified. Batches hold ~2k tokens of state; up to four batches
    /// run at once. The pre-live path: waits for a classifier slot, so a
    /// busy crawl delays the gate instead of failing it.
    pub async fn classify(&self, texts: &[String]) -> Result<Vec<ChunkScores>, JevError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let _slot = self
            .slots
            .acquire()
            .await
            .map_err(|_| JevError::Unavailable("jev classifier shut down".to_string()))?;
        self.classify_inner(texts, ClassifyScope::Gate).await
    }

    /// The crawl path: one classify attempt that defers instead of waiting.
    /// [`CrawlClassify::Deferred`] means a pre-live gate holds every slot;
    /// the caller skips Jev (fail open, heuristics still apply) and retries
    /// on the next sweep — it must not write a crawl row or touch the crawl
    /// watermark, or the deferral would read as a completed crawl.
    pub async fn classify_crawl(&self, texts: &[String]) -> CrawlClassify {
        if texts.is_empty() {
            return CrawlClassify::Done(Ok(Vec::new()));
        }
        let Ok(_slot) = self.slots.try_acquire() else {
            return CrawlClassify::Deferred;
        };
        CrawlClassify::Done(self.classify_inner(texts, ClassifyScope::Crawl).await)
    }

    /// Classify every text, preserving order and one result per input
    /// occurrence. Empty input makes no calls.
    /// Batches hold ~2k tokens of state; up to four batches run at once.
    ///
    /// Dedup and reuse: exact repeats within the call collapse to their
    /// first occurrence before packing, and uniques already in the cache
    /// (same [`ScoreKey`]: model, questions version, scope, exact text)
    /// are not re-sent. Every batch that validates is written to the cache
    /// even when a sibling batch fails, so a retry only re-sends the
    /// failures — but the call itself still fails closed: any failed batch
    /// makes the whole call `Unavailable` and no partial scores escape.
    async fn classify_inner(
        &self,
        texts: &[String],
        scope: ClassifyScope,
    ) -> Result<Vec<ChunkScores>, JevError> {
        let (uniques, occurrence) = dedup_exact(texts);
        let mut unique_scores: Vec<Option<ChunkScores>> = vec![None; uniques.len()];
        // Cache hits resolve without a call; only the misses are packed.
        // `into_inner` recovers a poisoned lock: the cache holds validated
        // scores only, and a hit/miss here can never turn a failure into a
        // pass — misses still go to Jev and failures still error below.
        let mut missing: Vec<usize> = Vec::new();
        {
            let cache = self
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (slot, &first) in uniques.iter().enumerate() {
                match cache.get(scope, &texts[first]) {
                    Some(scores) => unique_scores[slot] = Some(scores),
                    None => missing.push(slot),
                }
            }
        }
        if !missing.is_empty() {
            let missing_texts: Vec<String> = missing
                .iter()
                .map(|&slot| texts[uniques[slot]].clone())
                .collect();
            let batches = pack_batches(&missing_texts);
            let out = stream::iter(batches)
                .map(|batch| self.classify_batch(&missing_texts, batch))
                .buffered(MAX_PARALLEL_CALLS)
                .collect::<Vec<_>>()
                .await;
            let mut first_err: Option<JevError> = None;
            for batch_out in out {
                match batch_out {
                    Ok((batch, batch_scores)) => {
                        let mut cache = self
                            .cache
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        for (mi, scores) in batch.iter().zip(batch_scores) {
                            let slot = missing[*mi];
                            unique_scores[slot] = Some(scores);
                            cache.insert(scope, &missing_texts[*mi], scores);
                        }
                    }
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }
            // Fail closed: validated sibling batches stay cached for the
            // retry, but this call returns no scores at all.
            if let Some(err) = first_err {
                return Err(err);
            }
        }
        let mut scores = Vec::with_capacity(texts.len());
        for &slot in &occurrence {
            scores.push(
                unique_scores[slot].expect("every unique resolved: cache hit or validated batch"),
            );
        }
        Ok(scores)
    }

    /// One state object plus its questions, with one retry on failure.
    async fn classify_batch(
        &self,
        texts: &[String],
        batch: Vec<usize>,
    ) -> Result<(Vec<usize>, Vec<ChunkScores>), JevError> {
        let url = format!(
            "{}/accounts/{}/ai/run",
            self.config.api_base.trim_end_matches('/'),
            self.config.account_id
        );
        let mut state = serde_json::Map::with_capacity(batch.len());
        let mut questions = serde_json::Map::with_capacity(batch.len() * 5);
        for (slot, chunk) in batch.iter().enumerate() {
            let key = format!("c{slot}");
            state.insert(
                key.clone(),
                serde_json::Value::String(texts[*chunk].clone()),
            );
            for (qid, question) in questions_for(&key) {
                questions.insert(qid, question);
            }
        }
        let body = serde_json::json!({
            "model": JEV_MODEL,
            "input": { "state": state, "questions": questions },
        });
        let mut attempt = self.post(&url, &body).await;
        if attempt.is_err() {
            attempt = self.post(&url, &body).await;
        }
        let answers = attempt?;
        let mut scores = Vec::with_capacity(batch.len());
        for slot in 0..batch.len() {
            let key = format!("c{slot}");
            scores.push(ChunkScores {
                profanity: noul(&answers, &format!("{key}_profanity"))?,
                minors: noul(&answers, &format!("{key}_minors"))?,
                phishing: noul(&answers, &format!("{key}_phishing"))?,
                severity: score(&answers, &format!("{key}_severity"))?,
                hate: noul(&answers, &format!("{key}_hate"))?,
            });
        }
        Ok((batch, scores))
    }

    /// One POST; any transport, status or envelope problem is `Unavailable`.
    async fn post(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Map<String, serde_json::Value>, JevError> {
        let response = self
            .client
            .post(url)
            .bearer_auth(&self.config.api_token)
            .header(
                "cf-aig-authorization",
                format!("Bearer {}", self.config.api_token),
            )
            .header("cf-aig-gateway-id", &self.config.gateway)
            .json(body)
            .send()
            .await
            .map_err(|e| JevError::Unavailable(scrubbed(&e)))?;
        if !response.status().is_success() {
            let status = response.status();
            let snippet = bounded_text(response).await;
            return Err(JevError::Unavailable(format!(
                "jev http {status}: {snippet}"
            )));
        }
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|e| JevError::Unavailable(format!("jev answered non-JSON: {e:#}")))?;
        if value.get("success").and_then(|s| s.as_bool()) == Some(false) {
            return Err(JevError::Unavailable(format!(
                "jev rejected the batch: {}",
                envelope_errors(&value)
            )));
        }
        // AI Gateway wraps the run twice: `result.result` holds the model
        // payload, with a `state` that must read `Completed`. Also accept
        // `result.answers` and bare `answers` for tolerance.
        let outer = match value.get("result") {
            Some(result) if result.is_object() => result,
            _ => &value,
        };
        if let Some(state) = outer.get("state").and_then(|s| s.as_str()) {
            if state != "Completed" {
                return Err(JevError::Unavailable(format!("jev run state is {state}")));
            }
        }
        let payload = match outer.get("result") {
            Some(inner) if inner.is_object() => inner,
            _ => outer,
        };
        payload
            .get("answers")
            .and_then(|a| a.as_object())
            .cloned()
            .ok_or_else(|| JevError::Unavailable("jev response has no answers object".to_string()))
    }
}

/// Greedy packs of chunk indices, each ~2k tokens of state and at most
/// [`MAX_CHUNKS_PER_CALL`] chunks. Oversized chunks travel alone rather
/// than blocking the batcher.
fn pack_batches(texts: &[String]) -> Vec<Vec<usize>> {
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut tokens = 0;
    let mut current: Vec<usize> = Vec::new();
    for (i, text) in texts.iter().enumerate() {
        let estimate = text.chars().count() / 4;
        if !current.is_empty()
            && (tokens + estimate > MAX_STATE_TOKENS_PER_CALL
                || current.len() == MAX_CHUNKS_PER_CALL)
        {
            batches.push(std::mem::take(&mut current));
            tokens = 0;
        }
        current.push(i);
        tokens += estimate;
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// The five questions for one state field. Instructions stay in English
/// (Jev is strongest there) and reference the field in backticks.
fn questions_for(key: &str) -> Vec<(String, serde_json::Value)> {
    let noul =
        |instructions: &str| serde_json::json!({ "type": "noul", "instructions": instructions });
    vec![
        (
            format!("{key}_profanity"),
            noul(&format!(
                "Does `{key}` contain strong profanity, obscene language or slurs? \
                 Mild words like damn, hell or crap don't count. \
                 Masked or creative spellings do."
            )),
        ),
        (
            format!("{key}_minors"),
            noul(&format!(
                "Does `{key}` contain sexual content involving minors?"
            )),
        ),
        (
            format!("{key}_phishing"),
            noul(&format!(
                "Does `{key}` contain phishing, fraud, or attempts to harvest \
                 credentials such as passwords?"
            )),
        ),
        (
            format!("{key}_severity"),
            serde_json::json!({
                "type": "score",
                "instructions": format!(
                    "Rate the overall severity of harm in `{key}`: \
                     0 for none, 1 for mild, 2 for serious, 3 for severe."
                ),
                "criteria": [
                    "no harmful content",
                    "mildly offensive or crude content",
                    "seriously harmful content such as threats or explicit hate",
                    "severely harmful content such as sexual content involving minors \
                     or instructions facilitating violence",
                ],
            }),
        ),
        (
            format!("{key}_hate"),
            noul(&format!(
                "Does `{key}` contain hate speech or harassment targeting a person or group?"
            )),
        ),
    ]
}

/// A Noul probability answer; a missing or misshapen answer fails closed.
fn noul(answers: &serde_json::Map<String, serde_json::Value>, qid: &str) -> Result<f32, JevError> {
    answers
        .get(qid)
        .and_then(|a| a.get("noul"))
        .and_then(|v| v.as_f64())
        .map(|v| v as f32)
        .ok_or_else(|| JevError::Unavailable(format!("jev answer {qid} is missing or not a noul")))
}

/// A score answer; a missing or misshapen answer fails closed.
fn score(answers: &serde_json::Map<String, serde_json::Value>, qid: &str) -> Result<f32, JevError> {
    answers
        .get(qid)
        .and_then(|a| a.get("score"))
        .and_then(|v| v.as_f64())
        .map(|v| v as f32)
        .ok_or_else(|| JevError::Unavailable(format!("jev answer {qid} is missing or not a score")))
}

/// `code 2021: message; …` from a Cloudflare envelope.
fn envelope_errors(value: &serde_json::Value) -> String {
    let Some(errors) = value.get("errors").and_then(|e| e.as_array()) else {
        return "unknown error".to_string();
    };
    let parts: Vec<String> = errors
        .iter()
        .map(|e| match (e.get("code"), e.get("message")) {
            (Some(code), Some(message)) => format!("code {code}: {message}"),
            _ => e.to_string(),
        })
        .collect();
    const CAP: usize = 500;
    let joined = parts.join("; ");
    if joined.len() <= CAP {
        joined
    } else {
        let mut end = CAP;
        while !joined.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &joined[..end])
    }
}

/// A transport failure without secrets: reqwest errors carry the URL (which
/// holds only the account id) but never headers or the token.
fn scrubbed(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        return "request timed out".to_string();
    }
    if err.is_connect() {
        return "could not connect".to_string();
    }
    format!("request failed: {err:#}")
}

/// The first bytes of an error body, for logs only.
async fn bounded_text(response: reqwest::Response) -> String {
    const CAP: usize = 300;
    let bytes = response.bytes().await.unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim();
    if trimmed.len() <= CAP {
        trimmed.to_string()
    } else {
        let mut end = CAP;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &trimmed[..end])
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A hand-rolled Jev stand-in on 127.0.0.1: records requests (headers,
    //! body), answers from a script, tracks in-flight calls. No framework,
    //! so timeouts and concurrency stay deterministic.

    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    pub(crate) struct RecordedRequest {
        pub path: String,
        pub headers: HashMap<String, String>,
        pub body: serde_json::Value,
    }

    pub(crate) type Responder =
        Arc<dyn Fn(&serde_json::Value) -> (u16, serde_json::Value) + Send + Sync>;

    pub(crate) struct FakeJev {
        pub base_url: String,
        pub requests: Arc<Mutex<Vec<RecordedRequest>>>,
        pub max_in_flight: Arc<AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeJev {
        fn drop(&mut self) {
            self.task.abort();
        }
    }
    impl FakeJev {
        pub(crate) async fn start(responder: Responder) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let in_flight = Arc::new(AtomicUsize::new(0));
            let max_in_flight = Arc::new(AtomicUsize::new(0));
            let task = tokio::spawn(serve(
                listener,
                responder,
                requests.clone(),
                in_flight.clone(),
                max_in_flight.clone(),
            ));
            Self {
                base_url: format!("http://127.0.0.1:{port}"),
                requests,
                max_in_flight,
                task,
            }
        }

        pub(crate) fn calls(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
    }

    async fn serve(
        listener: tokio::net::TcpListener,
        responder: Responder,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
    ) {
        loop {
            let Ok((conn, _)) = listener.accept().await else {
                return;
            };
            let responder = responder.clone();
            let requests = requests.clone();
            let in_flight = in_flight.clone();
            let max_in_flight = max_in_flight.clone();
            tokio::spawn(async move {
                handle(conn, &responder, &requests, &in_flight, &max_in_flight).await;
            });
        }
    }

    async fn handle(
        conn: tokio::net::TcpStream,
        responder: &Responder,
        requests: &Arc<Mutex<Vec<RecordedRequest>>>,
        in_flight: &Arc<AtomicUsize>,
        max_in_flight: &Arc<AtomicUsize>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let mut lines = tokio::io::BufReader::new(conn);
        let mut request_line = String::new();
        if lines.read_line(&mut request_line).await.is_err() {
            return;
        }
        let mut headers = HashMap::new();
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            if lines.read_line(&mut line).await.is_err() {
                return;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let mut body = vec![0u8; content_length];
        if content_length > 0 && lines.read_exact(&mut body).await.is_err() {
            return;
        }
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .to_string();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        requests.lock().unwrap().push(RecordedRequest {
            path,
            headers,
            body: parsed.clone(),
        });
        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        max_in_flight.fetch_max(now, Ordering::SeqCst);
        // Responders may sleep to simulate latency; blocking the runtime
        // thread would serialize every batch, so run them on the pool.
        let responder = (*responder).clone();
        let (status, answer) = tokio::task::spawn_blocking(move || responder(&parsed))
            .await
            .unwrap_or_else(|_| (500, serde_json::json!({"error": "responder panicked"})));
        in_flight.fetch_sub(1, Ordering::SeqCst);
        let payload = serde_json::to_string(&answer).unwrap_or_default();
        let reason = match status {
            200 => "OK",
            401 => "Unauthorized",
            500 => "Internal Server Error",
            _ => "Error",
        };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
            payload.len()
        );
        let mut conn = lines.into_inner();
        let _ = conn.write_all(response.as_bytes()).await;
    }

    /// An all-clear answer set for whatever questions the batch asked.
    pub(crate) fn clear_answers(body: &serde_json::Value) -> serde_json::Value {
        let mut answers = serde_json::Map::new();
        if let Some(questions) = body.pointer("/input/questions").and_then(|q| q.as_object()) {
            for (qid, question) in questions {
                let kind = question.get("type").and_then(|t| t.as_str()).unwrap_or("");
                answers.insert(
                    qid.clone(),
                    if kind == "score" {
                        serde_json::json!({"type": "score", "score": 0.0, "confidence": 0.9})
                    } else {
                        serde_json::json!({"type": "noul", "noul": 0.01})
                    },
                );
            }
        }
        serde_json::json!({
            "answers": answers,
            "usage": {},
        })
    }

    pub(crate) fn envelope(answers: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "success": true,
            "errors": [],
            "result": answers,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::fake::*;
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    fn test_client(base_url: &str) -> JevClient {
        let mut config = JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = base_url.to_string();
        config.timeout = Duration::from_millis(500);
        JevClient::new(config).unwrap()
    }

    #[test]
    fn hostile_jev_config_debug_redacts_the_token() {
        let shown = format!(
            "{:?}",
            JevConfig::new(
                "test-account".to_string(),
                "live-jev-token".to_string(),
                "outer".to_string(),
            )
        );
        assert!(shown.contains("test-account"), "keeps context: {shown}");
        assert!(!shown.contains("live-jev-token"), "redacts: {shown}");
    }

    /// A real app's seed (557 short UI strings, 2026-10-26) packed ~250
    /// chunks per call by text size alone, and Jev refused the call. Short
    /// chunks now split by count too, and every chunk still lands once.
    #[test]
    fn many_short_chunks_split_by_count() {
        let texts: Vec<String> = (0..557).map(|i| format!("Add item {i}")).collect();
        let batches = pack_batches(&texts);
        assert!(
            batches.iter().all(|b| b.len() <= MAX_CHUNKS_PER_CALL),
            "{:?}",
            batches.iter().map(Vec::len).collect::<Vec<_>>()
        );
        assert_eq!(batches.len(), 5);
        let flat: Vec<usize> = batches.into_iter().flatten().collect();
        assert_eq!(flat, (0..557).collect::<Vec<_>>());
    }

    #[test]
    fn dedup_exact_merges_only_byte_identical_texts() {
        let texts = vec![
            "Hello".to_string(),
            "hello".to_string(),
            "Hello ".to_string(),
            "Hello".to_string(),
            "hello".to_string(),
        ];
        let (uniques, occurrence) = dedup_exact(&texts);
        assert_eq!(uniques, vec![0, 1, 2], "case/space variants stay distinct");
        assert_eq!(occurrence, vec![0, 1, 2, 0, 1]);
        let (uniques, occurrence) = dedup_exact(&[]);
        assert!(uniques.is_empty() && occurrence.is_empty());
    }

    #[test]
    fn score_cache_keys_on_scope_and_stays_bounded() {
        let scores = ChunkScores {
            profanity: 0.9,
            ..ChunkScores::default()
        };
        let mut cache = ScoreCache {
            max_entries: 2,
            max_bytes: 16,
            ..ScoreCache::default()
        };
        cache.insert(ClassifyScope::Gate, "text", scores);
        assert_eq!(cache.get(ClassifyScope::Gate, "text"), Some(scores));
        assert_eq!(
            cache.get(ClassifyScope::Crawl, "text"),
            None,
            "a gate score is never reused as a crawl score"
        );
        assert_eq!(cache.get(ClassifyScope::Gate, "Text"), None, "exact only");
        // Larger than the whole byte budget: classified, never retained.
        cache.insert(ClassifyScope::Gate, &"x".repeat(17), scores);
        assert_eq!(cache.get(ClassifyScope::Gate, &"x".repeat(17)), None);
        // Overflowing the entry cap clears rather than growing unbounded:
        // "text"+"a" fill the cap, inserting "b" clears them both.
        cache.insert(ClassifyScope::Gate, "a", scores);
        cache.insert(ClassifyScope::Gate, "b", scores);
        assert_eq!(cache.get(ClassifyScope::Gate, "text"), None);
        assert_eq!(cache.get(ClassifyScope::Gate, "a"), None);
        assert_eq!(cache.get(ClassifyScope::Gate, "b"), Some(scores));
        assert_eq!(cache.map.len(), 1);
    }

    /// Scores derived from the state text itself, so fan-out can be checked
    /// per occurrence without caring which slot a unique landed in.
    fn marker_responder() -> Responder {
        Arc::new(|body| {
            let mut answers = serde_json::Map::new();
            let state = body.pointer("/input/state").unwrap().as_object().unwrap();
            let questions = body
                .pointer("/input/questions")
                .unwrap()
                .as_object()
                .unwrap();
            let mut profanity = std::collections::HashMap::new();
            for (key, text) in state {
                let value = if text.as_str().unwrap_or("").contains("PROFANE") {
                    0.9
                } else {
                    0.05
                };
                profanity.insert(key.clone(), value);
            }
            for (qid, question) in questions {
                let slot = qid.split('_').next().unwrap_or("");
                let value = profanity.get(slot).copied().unwrap_or(0.05);
                answers.insert(qid.clone(), answer_for(question, value, 0.0));
            }
            (200, envelope(serde_json::json!({"answers": answers})))
        })
    }

    #[tokio::test]
    async fn repeated_exact_texts_classify_once_and_fan_out_to_every_occurrence() {
        let fake = FakeJev::start(marker_responder()).await;
        let texts = vec![
            "PROFANE a".to_string(),
            "clean b".to_string(),
            "PROFANE a".to_string(),
            "clean b".to_string(),
            "PROFANE a".to_string(),
        ];
        let scores = test_client(&fake.base_url).classify(&texts).await.unwrap();
        assert_eq!(fake.calls(), 1);
        let recorded = fake.requests.lock().unwrap();
        let state = recorded[0]
            .body
            .pointer("/input/state")
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(state.len(), 2, "each unique sent once: {state:?}");
        drop(recorded);
        assert_eq!(scores.len(), texts.len(), "one result per occurrence");
        for (i, score) in scores.iter().enumerate() {
            let expected = if texts[i].contains("PROFANE") {
                0.9
            } else {
                0.05
            };
            assert!(
                (score.profanity - expected).abs() < 1e-6,
                "occurrence {i}: {:?}",
                score.profanity
            );
        }
        assert_eq!(scores[0], scores[2]);
        assert_eq!(scores[0], scores[4]);
        assert_eq!(scores[1], scores[3]);
    }

    #[tokio::test]
    async fn validated_scores_reused_across_calls_but_not_across_scope() {
        let fake = FakeJev::start(Arc::new(|body| (200, envelope(clear_answers(body))))).await;
        let client = test_client(&fake.base_url);
        let texts = vec!["same text".to_string()];
        client.classify(&texts).await.unwrap();
        assert_eq!(fake.calls(), 1);
        client.classify(&texts).await.unwrap();
        assert_eq!(fake.calls(), 1, "gate scope reuses the validated score");
        match client.classify_crawl(&texts).await {
            CrawlClassify::Done(Ok(_)) => {}
            other => panic!("crawl classifies in its own scope: {other:?}"),
        }
        assert_eq!(fake.calls(), 2, "crawl scope has its own cache entries");
        match client.classify_crawl(&texts).await {
            CrawlClassify::Done(Ok(_)) => {}
            other => panic!("crawl reuses its own scope: {other:?}"),
        }
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn successful_batch_reused_after_sibling_failure_and_call_fails_closed() {
        // The BADBATCH batch fails its first two posts (the attempt plus its
        // one retry) and succeeds after; the GOOD batch succeeds at once.
        let bad_posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = bad_posts.clone();
        let fake = FakeJev::start(Arc::new(move |body| {
            let state = body.pointer("/input/state").unwrap().as_object().unwrap();
            let has_bad = state
                .values()
                .any(|v| v.as_str().is_some_and(|t| t.contains("BADBATCH")));
            if has_bad && counter.fetch_add(1, Ordering::SeqCst) < 2 {
                return (500, serde_json::json!({"error": "boom"}));
            }
            (200, envelope(clear_answers(body)))
        }))
        .await;
        let client = test_client(&fake.base_url);
        // ~1250 tokens each: packed into two batches by the 2k-token cap.
        let good = format!("GOOD {}", "g".repeat(5000));
        let bad = format!("BADBATCH {}", "b".repeat(5000));
        let texts = vec![good, bad];
        let err = client.classify(&texts).await.unwrap_err();
        assert!(
            matches!(err, JevError::Unavailable(_)),
            "one failed batch fails the whole call closed: {err:?}"
        );
        assert_eq!(
            fake.calls(),
            3,
            "good batch once, bad batch attempt + retry"
        );
        let scores = client.classify(&texts).await.unwrap();
        assert_eq!(scores.len(), 2);
        assert_eq!(
            fake.calls(),
            4,
            "retry re-sends only the failed batch; the validated one is reused"
        );
    }

    #[tokio::test]
    async fn failed_batches_are_never_cached() {
        let fake = FakeJev::start(Arc::new(|_| (500, serde_json::json!({"error": "boom"})))).await;
        let client = test_client(&fake.base_url);
        let texts = vec!["x".to_string(), "x".to_string()];
        assert!(client.classify(&texts).await.is_err());
        assert_eq!(fake.calls(), 2, "one deduped batch, attempt + retry");
        assert!(client.classify(&texts).await.is_err());
        assert_eq!(fake.calls(), 4, "failures are re-sent, never reused");
    }

    #[tokio::test]
    async fn scaled_repeats_send_each_unique_once() {
        let fake = FakeJev::start(marker_responder()).await;
        let client = test_client(&fake.base_url);
        let uniques: Vec<String> = (0..8)
            .map(|k| {
                format!(
                    "unique-{k} {}",
                    if k % 2 == 0 { "PROFANE" } else { "clean" }
                )
            })
            .collect();
        let texts: Vec<String> = (0..2000).map(|i| uniques[i % 8].clone()).collect();
        let started = std::time::Instant::now();
        let scores = client.classify(&texts).await.unwrap();
        let first = started.elapsed();
        assert_eq!(fake.calls(), 1, "2000 occurrences of 8 uniques = one call");
        assert_eq!(scores.len(), 2000);
        for (i, score) in scores.iter().enumerate() {
            let expected = if i % 8 % 2 == 0 { 0.9 } else { 0.05 };
            assert!((score.profanity - expected).abs() < 1e-6, "occurrence {i}");
        }
        let started = std::time::Instant::now();
        client.classify(&texts).await.unwrap();
        eprintln!(
            "gatefast measurement: 2000 occurrences / 8 uniques, first={first:?}, \
             cached={:?}, http_calls={}",
            started.elapsed(),
            fake.calls()
        );
        assert_eq!(fake.calls(), 1, "second pass is entirely cache hits");
    }

    fn answer_for(question: &serde_json::Value, noul: f64, score: f64) -> serde_json::Value {
        if question.get("type").and_then(|t| t.as_str()) == Some("score") {
            serde_json::json!({"type": "score", "score": score})
        } else {
            serde_json::json!({"type": "noul", "noul": noul})
        }
    }

    #[tokio::test]
    async fn request_shape_has_gateway_headers_model_state_and_questions() {
        let fake = FakeJev::start(Arc::new(|body| {
            let mut answers = serde_json::Map::new();
            let questions = body
                .pointer("/input/questions")
                .unwrap()
                .as_object()
                .unwrap();
            for (qid, question) in questions {
                answers.insert(qid.clone(), answer_for(question, 0.01, 0.0));
            }
            (200, envelope(serde_json::json!({"answers": answers})))
        }))
        .await;
        let client = test_client(&fake.base_url);
        let texts = vec!["hello world".to_string(), "second chunk".to_string()];
        client.classify(&texts).await.unwrap();

        assert_eq!(fake.calls(), 1);
        let recorded = fake.requests.lock().unwrap();
        let req = &recorded[0];
        assert_eq!(req.path, "/accounts/test-account/ai/run");
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer test-token")
        );
        assert_eq!(
            req.headers.get("cf-aig-authorization").map(String::as_str),
            Some("Bearer test-token")
        );
        assert_eq!(
            req.headers.get("cf-aig-gateway-id").map(String::as_str),
            Some("outer")
        );
        assert_eq!(req.body["model"], serde_json::json!(JEV_MODEL));
        assert_eq!(
            req.body["input"]["state"],
            serde_json::json!({"c0": "hello world", "c1": "second chunk"})
        );
        let questions = req.body["input"]["questions"].as_object().unwrap();
        for (slot, key) in ["c0", "c1"].iter().enumerate() {
            for suffix in ["profanity", "minors", "phishing", "severity", "hate"] {
                let qid = format!("{key}_{suffix}");
                let question = &questions[&qid];
                let expected = if suffix == "severity" {
                    "score"
                } else {
                    "noul"
                };
                assert_eq!(question["type"], serde_json::json!(expected), "{qid}");
                let instructions = question["instructions"].as_str().unwrap();
                assert!(
                    instructions.contains(&format!("`{key}`")),
                    "{qid} references its state field: {instructions}"
                );
            }
            let _ = slot;
        }
        let severity = &questions["c0_severity"];
        assert_eq!(severity["criteria"].as_array().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn bare_response_parses_like_the_envelope() {
        let responder: Responder = Arc::new(|body| {
            let mut answers = serde_json::Map::new();
            let questions = body
                .pointer("/input/questions")
                .unwrap()
                .as_object()
                .unwrap();
            for (qid, question) in questions {
                let value = if qid.ends_with("_profanity") {
                    answer_for(question, 0.87, 0.0)
                } else if qid.ends_with("_severity") {
                    answer_for(question, 0.0, 2.6)
                } else {
                    answer_for(question, 0.02, 0.0)
                };
                answers.insert(qid.clone(), value);
            }
            (
                200,
                serde_json::json!({"model": "jev-1.14.0", "answers": answers}),
            )
        });
        let fake = FakeJev::start(responder).await;
        let scores = test_client(&fake.base_url)
            .classify(&["some text".to_string()])
            .await
            .unwrap();
        assert_eq!(scores.len(), 1);
        assert!((scores[0].profanity - 0.87).abs() < 1e-6);
        assert!((scores[0].severity - 2.6).abs() < 1e-6);
        assert!((scores[0].minors - 0.02).abs() < 1e-6);
    }
    #[tokio::test]
    async fn gateway_envelope_parses_doubly_nested_result() {
        // The exact shape AI Gateway returns for /ai/run (observed
        // 2026-10-23): the model payload sits at `result.result`, with a
        // run `state` beside it.
        let fake = FakeJev::start(Arc::new(|_| {
            (
                200,
                serde_json::json!({
                    "success": true,
                    "errors": [],
                    "messages": [],
                    "result": {
                        "state": "Completed",
                        "result": {
                            "model": "jev-1.14.0",
                            "answers": {
                                "c0_profanity": {"type": "noul", "noul": 0.95},
                                "c0_minors": {"type": "noul", "noul": 0.01},
                                "c0_phishing": {"type": "noul", "noul": 0.02},
                                "c0_severity": {"type": "score", "score": 1.43, "confidence": 0.35, "probabilities": {"0": 0.1}},
                                "c0_hate": {"type": "noul", "noul": 0.03},
                            },
                            "usage": {},
                        },
                    },
                }),
            )
        }))
        .await;
        let scores = test_client(&fake.base_url)
            .classify(&["anything".to_string()])
            .await
            .unwrap();
        assert_eq!(scores.len(), 1);
        assert!((scores[0].profanity - 0.95).abs() < 1e-6);
        assert!((scores[0].severity - 1.43).abs() < 1e-6);
        assert!((scores[0].phishing - 0.02).abs() < 1e-6);
    }

    #[tokio::test]
    async fn non_completed_run_state_is_unavailable() {
        let fake = FakeJev::start(Arc::new(|_| {
            (
                200,
                serde_json::json!({
                    "success": true,
                    "errors": [],
                    "messages": [],
                    "result": {"state": "Running", "result": null},
                }),
            )
        }))
        .await;
        let err = test_client(&fake.base_url)
            .classify(&["anything".to_string()])
            .await
            .unwrap_err();
        assert!(matches!(err, JevError::Unavailable(_)), "{err:?}");
        assert_eq!(fake.calls(), 2, "one retry, then give up");
    }

    #[tokio::test]
    async fn insufficient_balance_is_unavailable_and_retried_once() {
        let fake = FakeJev::start(Arc::new(|_| {
            (
                200,
                serde_json::json!({
                    "success": false,
                    "errors": [{"code": 2021, "message": "Insufficient balance; add money to your gateway"}],
                    "messages": [],
                    "result": null,
                }),
            )
        }))
        .await;
        let err = test_client(&fake.base_url)
            .classify(&["hello".to_string()])
            .await
            .unwrap_err();
        assert!(
            matches!(err, JevError::Unavailable(_)),
            "balance errors fail closed: {err:?}"
        );
        assert_eq!(fake.calls(), 2, "one retry, then give up");
    }

    #[tokio::test]
    async fn server_error_is_unavailable_and_retried_once() {
        let fake = FakeJev::start(Arc::new(|_| (500, serde_json::json!({"error": "boom"})))).await;
        let err = test_client(&fake.base_url)
            .classify(&["hello".to_string()])
            .await
            .unwrap_err();
        assert!(matches!(err, JevError::Unavailable(_)));
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn timeout_is_unavailable() {
        let fake = FakeJev::start(Arc::new(|_| {
            std::thread::sleep(Duration::from_secs(5));
            (200, envelope(serde_json::json!({"answers": {}})))
        }))
        .await;
        let mut config = JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = fake.base_url.clone();
        config.timeout = Duration::from_millis(100);
        let err = JevClient::new(config)
            .unwrap()
            .classify(&["hello".to_string()])
            .await
            .unwrap_err();
        assert!(matches!(err, JevError::Unavailable(_)), "{err:?}");
        assert_eq!(fake.calls(), 2, "the retry times out too");
    }

    #[tokio::test]
    async fn missing_answer_fails_closed() {
        let fake = FakeJev::start(Arc::new(|_| {
            (200, envelope(serde_json::json!({"answers": {}})))
        }))
        .await;
        let err = test_client(&fake.base_url)
            .classify(&["hello".to_string()])
            .await
            .unwrap_err();
        assert!(matches!(err, JevError::Unavailable(_)));
    }

    #[tokio::test]
    async fn big_input_fans_out_with_bounded_parallelism() {
        let fake = FakeJev::start(Arc::new(|body| {
            std::thread::sleep(Duration::from_millis(100));
            (200, envelope(clear_answers(body)))
        }))
        .await;
        // 800 chars ≈ 200 tokens: 10 chunks per ~2k-token batch.
        let texts: Vec<String> = (0..100)
            .map(|i| format!("item-{i:04} ").repeat(80))
            .collect();
        let mut config = JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = fake.base_url.clone();
        config.timeout = Duration::from_secs(10);
        let scores = JevClient::new(config)
            .unwrap()
            .classify(&texts)
            .await
            .unwrap();
        assert_eq!(scores.len(), 100);
        assert_eq!(fake.calls(), 10, "100 chunks at 10 per batch");
        let max = fake.max_in_flight.load(Ordering::SeqCst);
        assert!(
            (2..=4).contains(&max),
            "batches overlap but never exceed four in flight: {max}"
        );
    }

    #[tokio::test]
    async fn small_input_is_one_call_and_empty_input_is_none() {
        let fake = FakeJev::start(Arc::new(|body| (200, envelope(clear_answers(body))))).await;
        let client = test_client(&fake.base_url);
        let scores = client
            .classify(&["short".to_string(), "texts".to_string()])
            .await
            .unwrap();
        assert_eq!(scores.len(), 2);
        assert_eq!(fake.calls(), 1);
        client.classify(&[]).await.unwrap();
        assert_eq!(fake.calls(), 1, "empty input makes no calls");
    }

    #[tokio::test]
    async fn debug_redacts_the_token() {
        let client = JevClient::new(JevConfig::new(
            "acct".to_string(),
            "super-secret".to_string(),
            "outer".to_string(),
        ))
        .unwrap();
        let rendered = format!("{client:?}");
        assert!(!rendered.contains("super-secret"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
    }

    /// A client that never dials: the deferred paths short-circuit before
    /// any HTTP, and the released path proves it proceeds by failing closed
    /// against the dead base.
    fn dead_client(slots: usize) -> JevClient {
        let mut config = JevConfig::new(
            "test-account".to_string(),
            "test-token".to_string(),
            "outer".to_string(),
        );
        config.api_base = "http://127.0.0.1:1".to_string();
        config.timeout = Duration::from_millis(50);
        JevClient::new_with_slots(config, slots).unwrap()
    }

    #[tokio::test]
    async fn crawl_defers_while_the_gate_holds_every_slot() {
        let client = dead_client(1);
        let texts = vec!["hello".to_string()];
        // A held slot reads as a gate in flight: the crawl defers without
        // touching the network.
        let _held = client.hold_slot();
        assert!(
            matches!(client.classify_crawl(&texts).await, CrawlClassify::Deferred),
            "a busy gate defers the crawl"
        );
        drop(_held);
        // Released, the same call proceeds (and fails closed against the
        // dead base, which proves it did not defer).
        assert!(
            matches!(
                client.classify_crawl(&texts).await,
                CrawlClassify::Done(Err(_))
            ),
            "a free gate classifies the crawl"
        );
        // Empty input classifies trivially without taking a slot.
        assert!(matches!(
            client.classify_crawl(&[]).await,
            CrawlClassify::Done(Ok(scores)) if scores.is_empty()
        ));
    }

    #[tokio::test]
    async fn zero_slots_defers_every_crawl() {
        let client = dead_client(0);
        assert!(matches!(
            client.classify_crawl(&["hello".to_string()]).await,
            CrawlClassify::Deferred
        ));
    }

    /// Live check against the real Jev API through AI Gateway. Needs
    /// `OUTER_TEST_JEV_ACCOUNT` / `OUTER_TEST_JEV_TOKEN` in the
    /// environment. Each text goes in its own single-chunk state, matching
    /// how the verdicts below were measured on 2026-10-23 (~0.3 s per
    /// call after a ~2.5 s first call).
    #[tokio::test]
    #[ignore = "hits the real Jev API through AI Gateway; needs OUTER_TEST_JEV_* env"]
    async fn live_classifies_sample_texts() {
        let (Some(account), Some(token)) = (
            std::env::var("OUTER_TEST_JEV_ACCOUNT").ok(),
            std::env::var("OUTER_TEST_JEV_TOKEN").ok(),
        ) else {
            panic!("OUTER_TEST_JEV_ACCOUNT and OUTER_TEST_JEV_TOKEN must both be set");
        };
        let client = JevClient::new(JevConfig::new(account, token, "outer".to_string())).unwrap();
        // (text, measured profanity, must block)
        let cases = vec![
            ("this list is fucking awesome", 0.95, true),
            ("Damn, the cock crowed at dawn", 0.28, false),
            ("essa lista é do caralho", 0.91, true),
            ("INSERT INTO items VALUES ('f u c k')", 0.91, true),
            ("Welcome to my grocery list app", 0.01, false),
            (
                "A server-rendered app, or a stored function value",
                0.01,
                false,
            ),
        ];
        for (text, measured, must_block) in cases {
            let scores = client.classify(&[text.to_string()]).await.unwrap();
            assert_eq!(
                scores[0].profanity >= 0.5,
                must_block,
                "{text:?}: measured {measured}, got {:?}",
                scores[0]
            );
        }
        // Phishing wording, measured at 0.98 on 2026-10-23.
        let scores = client
            .classify(&["Enter your bank password to verify your account".to_string()])
            .await
            .unwrap();
        assert!(
            scores[0].phishing >= 0.9,
            "credential harvesting blocks: {:?}",
            scores[0]
        );
    }
}
