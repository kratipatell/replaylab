use crate::types::Candle;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

pub const DEFAULT_BINANCE_BASE_URL: &str = "https://api.binance.com";
const YEAR_MS: i64 = 365 * 24 * 60 * 60 * 1_000;
static CACHE_WRITE_LOCK: Mutex<()> = Mutex::new(());
static BINANCE_BAN: RateLimitState = RateLimitState::new();
static LAST_USED_WEIGHT_1M: AtomicU64 = AtomicU64::new(0);
const PAGE_PAUSE_MS: u64 = 100;
const USED_WEIGHT_SOFT_LIMIT: u64 = 600;
const USED_WEIGHT_PAUSE_MS: u64 = 500;
const DEFAULT_BAN_SECS: i64 = 60;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PrewarmSpec {
    pub symbol: String,
    pub interval: String,
    pub years: u32,
}

#[derive(Debug, Clone)]
pub struct PrewarmState {
    pub done: Arc<AtomicBool>,
    pub error: Arc<Mutex<Option<String>>>,
}

impl PrewarmState {
    pub fn new(done: bool) -> Self {
        Self {
            done: Arc::new(AtomicBool::new(done)),
            error: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(test)]
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    fn set_error(&self, message: String) {
        if let Ok(mut error) = self.error.lock() {
            if error.is_none() {
                *error = Some(message);
            }
        }
    }
}

pub fn base_host(base_url: &str) -> String {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "invalid".to_string())
}

#[derive(Debug, thiserror::Error)]
pub enum FeedError {
    #[error("invalid symbol: expected 2 to 20 characters, got {0}")]
    BadSymbolLen(usize),
    #[error("invalid symbol: {0:?}")]
    BadSymbol(String),
    #[error("row {0}: invalid {1} number: {2}")]
    BadNumber(usize, String, String),
    #[error("row {0}: invalid {1}, expected string or number, got {2}")]
    BadType(usize, String, String),
    #[error("row {0}: open time out of range: {1}")]
    BadTimeRange(usize, u64),
    #[error("row {0}: invalid open time: {1}")]
    BadTime(usize, String),
    #[error("row {0}: invalid open time, expected number, got {1}")]
    BadTimeType(usize, String),
    #[error("invalid JSON: {0}")]
    BadJson(String),
    #[error("invalid klines: expected top-level JSON array")]
    BadTopLevel,
    #[error("row {0}: expected JSON array")]
    BadRow(usize),
    #[error("row {0}: expected at least 5 fields, got {1}")]
    BadFields(usize, usize),
    #[error("candle {0}: timestamps not strictly ascending ({1} <= {2})")]
    BadTs(usize, i64, i64),
    #[error("candle {0}: {1} is not finite: {2}")]
    BadFinite(usize, String, f64),
    #[error("candle {0}: high ({1}) < low ({2})")]
    BadHighLow(usize, f64, f64),
    #[error("candle {0}: high ({1}) < max(open, close) ({2})")]
    BadHigh(usize, f64, f64),
    #[error("candle {0}: low ({1}) > min(open, close) ({2})")]
    BadLow(usize, f64, f64),
    #[error("request failed: {0}")]
    Request(String),
    #[error("HTTP {status}: {body}")]
    Http {
        status: String,
        body: String,
        retry_after: Option<String>,
    },
    #[error("market data is temporarily rate limited, retry after {0} UTC")]
    RateLimited(String),
    #[error("failed to read response body: {0}")]
    BadBody(String),
    #[error("unknown interval: {0}")]
    BadInterval(String),
    #[error("page_limit must be greater than 0")]
    BadPageLimit,
    #[error("source did not advance")]
    NoAdvance,
    #[error("too many candles")]
    TooMany,
    #[error("timestamp overflow")]
    Overflow,
    #[error("failed to read cache: {0}")]
    BadRead(String),
    #[error("invalid cache row {0}: expected 5 fields, got {1}")]
    BadCacheRow(usize, usize),
    #[error("invalid cache ts on row {0}: {1:?}")]
    BadCacheTs(usize, String),
    #[error("invalid cache open on row {0}: {1:?}")]
    BadCacheOpen(usize, String),
    #[error("invalid cache high on row {0}: {1:?}")]
    BadCacheHigh(usize, String),
    #[error("invalid cache low on row {0}: {1:?}")]
    BadCacheLow(usize, String),
    #[error("invalid cache close on row {0}: {1:?}")]
    BadCacheClose(usize, String),
    #[error("failed to format cache: {0}")]
    BadFormat(String),
    #[error("failed to write cache: {0}")]
    BadWrite(String),
    #[error("failed to create cache dir: {0}")]
    BadDir(String),
    #[error("failed to lock cache writes: {0}")]
    CacheLock(String),
    #[error("{0}")]
    Bundled(String),
}

#[derive(Debug, Default)]
pub struct RateLimitState {
    until_ms: AtomicI64,
}

impl RateLimitState {
    pub const fn new() -> Self {
        Self {
            until_ms: AtomicI64::new(0),
        }
    }

    fn active_until(&self, now_ms: i64) -> Option<i64> {
        let until = self.until_ms.load(Ordering::Acquire);
        (now_ms < until).then_some(until)
    }

    fn extend(&self, until_ms: i64) -> i64 {
        self.until_ms.fetch_max(until_ms, Ordering::AcqRel);
        self.until_ms.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn set_until_ms(&self, until_ms: i64) {
        self.until_ms.store(until_ms, Ordering::Release);
    }
}

fn format_utc_hhmm(until_ms: i64) -> String {
    let seconds_in_day = until_ms.div_euclid(1_000).rem_euclid(86_400);
    format!(
        "{:02}:{:02}",
        seconds_in_day / 3_600,
        (seconds_in_day % 3_600) / 60
    )
}

fn ensure_not_rate_limited(state: &RateLimitState, now_ms: i64) -> Result<(), FeedError> {
    match state.active_until(now_ms) {
        Some(until) => Err(FeedError::RateLimited(format_utc_hhmm(until))),
        None => Ok(()),
    }
}

fn status_code(status: &str) -> Option<u16> {
    status
        .split_whitespace()
        .next()
        .and_then(|code| code.parse().ok())
}

fn first_integer(text: &str) -> Option<i64> {
    text.split(|c: char| !c.is_ascii_digit())
        .find(|part| !part.is_empty())
        .and_then(|part| part.parse().ok())
}

fn ban_until_from_body(body: &str) -> Option<i64> {
    let lowered = body.to_ascii_lowercase();
    let after_until = lowered
        .split_once("until")
        .map(|(_, rest)| rest)
        .unwrap_or(&lowered);
    first_integer(after_until)
}

fn normalize_ban_time(value: i64, now_ms: i64, from_body: bool) -> i64 {
    if value <= 0 {
        return now_ms.saturating_add(DEFAULT_BAN_SECS.saturating_mul(1_000));
    }
    if from_body && value >= 1_000_000_000_000 {
        value
    } else if from_body && value >= 1_000_000_000 {
        value.saturating_mul(1_000)
    } else {
        now_ms.saturating_add(value.saturating_mul(1_000))
    }
}

fn ban_until_from_error(error: &FeedError, now_ms: i64) -> Option<i64> {
    let FeedError::Http {
        status,
        body,
        retry_after,
    } = error
    else {
        return None;
    };
    if !matches!(status_code(status), Some(418 | 429)) {
        return None;
    }
    let retry_seconds = retry_after.as_deref().and_then(first_integer);
    match retry_seconds {
        Some(seconds) => Some(normalize_ban_time(seconds, now_ms, false)),
        None => ban_until_from_body(body).map(|value| normalize_ban_time(value, now_ms, true)),
    }
}

fn record_ban(
    error: FeedError,
    state: &RateLimitState,
    now_ms: i64,
) -> Result<Vec<Candle>, FeedError> {
    let Some(until) = ban_until_from_error(&error, now_ms) else {
        return Err(error);
    };
    let effective_until = state.extend(until);
    Err(FeedError::RateLimited(format_utc_hhmm(effective_until)))
}

pub fn interval_ms(interval: &str) -> Option<i64> {
    match interval {
        "1m" => Some(60_000),
        "5m" => Some(5 * 60_000),
        "15m" => Some(15 * 60_000),
        "1h" => Some(3_600_000),
        "4h" => Some(4 * 3_600_000),
        "1d" => Some(86_400_000),
        _ => None,
    }
}

pub fn validate_symbol(symbol: &str) -> Result<(), FeedError> {
    let len = symbol.len();
    if !(2..=20).contains(&len) {
        return Err(FeedError::BadSymbolLen(len));
    }
    if !symbol
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err(FeedError::BadSymbol(symbol.to_string()));
    }
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn latest_closed_open_ts(now_ms: i64, step_ms: i64) -> i64 {
    (now_ms - now_ms.rem_euclid(step_ms)) - step_ms
}

pub fn drop_unclosed(candles: Vec<Candle>, step_ms: i64, now_ms: i64) -> Vec<Candle> {
    candles
        .into_iter()
        .filter(|c| c.ts.saturating_add(step_ms) <= now_ms)
        .collect()
}

pub fn find_gaps(candles: &[Candle], step_ms: i64) -> Vec<(i64, i64)> {
    let mut gaps = Vec::new();
    for w in candles.windows(2) {
        if w[1].ts.saturating_sub(w[0].ts) > step_ms {
            gaps.push((w[0].ts, w[1].ts));
        }
    }
    gaps
}

fn parse_f64(value: &serde_json::Value, row: usize, field: &str) -> Result<f64, FeedError> {
    match value {
        serde_json::Value::String(s) => s
            .parse::<f64>()
            .map_err(|_| FeedError::BadNumber(row, field.to_string(), format!("{s:?}"))),
        serde_json::Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| FeedError::BadNumber(row, field.to_string(), n.to_string())),
        other => Err(FeedError::BadType(
            row,
            field.to_string(),
            other.to_string(),
        )),
    }
}

fn parse_ts(value: &serde_json::Value, row: usize) -> Result<i64, FeedError> {
    match value {
        serde_json::Value::Number(n) => {
            if let Some(v) = n.as_i64() {
                Ok(v)
            } else if let Some(v) = n.as_u64() {
                i64::try_from(v).map_err(|_| FeedError::BadTimeRange(row, v))
            } else if let Some(v) = n.as_f64() {
                Ok(v as i64)
            } else {
                Err(FeedError::BadTime(row, n.to_string()))
            }
        }
        serde_json::Value::String(s) => s
            .parse::<i64>()
            .map_err(|_| FeedError::BadTime(row, format!("{s:?}"))),
        other => Err(FeedError::BadTimeType(row, other.to_string())),
    }
}

pub fn parse_klines(json: &str) -> Result<Vec<Candle>, FeedError> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| FeedError::BadJson(e.to_string()))?;
    let rows = value.as_array().ok_or(FeedError::BadTopLevel)?;
    let mut out = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let cols = row.as_array().ok_or(FeedError::BadRow(i))?;
        if cols.len() < 5 {
            return Err(FeedError::BadFields(i, cols.len()));
        }
        let ts = parse_ts(&cols[0], i)?;
        let open = parse_f64(&cols[1], i, "open")?;
        let high = parse_f64(&cols[2], i, "high")?;
        let low = parse_f64(&cols[3], i, "low")?;
        let close = parse_f64(&cols[4], i, "close")?;
        out.push(Candle {
            ts,
            open,
            high,
            low,
            close,
        });
    }
    Ok(out)
}

pub fn validate_candles(c: &[Candle]) -> Result<(), FeedError> {
    for (i, candle) in c.iter().enumerate() {
        if i > 0 && candle.ts <= c[i - 1].ts {
            return Err(FeedError::BadTs(i, candle.ts, c[i - 1].ts));
        }
        for (name, v) in [
            ("open", candle.open),
            ("high", candle.high),
            ("low", candle.low),
            ("close", candle.close),
        ] {
            if !v.is_finite() {
                return Err(FeedError::BadFinite(i, name.to_string(), v));
            }
        }
        if candle.high < candle.low {
            return Err(FeedError::BadHighLow(i, candle.high, candle.low));
        }
        let max_oc = candle.open.max(candle.close);
        let min_oc = candle.open.min(candle.close);
        if candle.high < max_oc {
            return Err(FeedError::BadHigh(i, candle.high, max_oc));
        }
        if candle.low > min_oc {
            return Err(FeedError::BadLow(i, candle.low, min_oc));
        }
    }
    Ok(())
}

pub trait KlineSource {
    fn fetch(
        &self,
        symbol: &str,
        interval: &str,
        start_ms: i64,
        end_ms: i64,
        limit: usize,
    ) -> Result<Vec<Candle>, FeedError>;
}

pub struct BinanceSource {
    pub base_url: String,
}

impl BinanceSource {
    pub fn new() -> Self {
        Self {
            base_url: DEFAULT_BINANCE_BASE_URL.to_string(),
        }
    }
}

impl Default for BinanceSource {
    fn default() -> Self {
        Self::new()
    }
}

fn used_weight_from_response(resp: &reqwest::blocking::Response) -> Option<u64> {
    resp.headers()
        .get("x-mbx-used-weight-1m")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

fn pace_binance_request() {
    if LAST_USED_WEIGHT_1M.load(Ordering::Acquire) >= USED_WEIGHT_SOFT_LIMIT {
        thread::sleep(Duration::from_millis(USED_WEIGHT_PAUSE_MS));
        LAST_USED_WEIGHT_1M.store(0, Ordering::Release);
    }
}

impl KlineSource for BinanceSource {
    fn fetch(
        &self,
        symbol: &str,
        interval: &str,
        start_ms: i64,
        end_ms: i64,
        limit: usize,
    ) -> Result<Vec<Candle>, FeedError> {
        ensure_not_rate_limited(&BINANCE_BAN, now_ms())?;
        pace_binance_request();
        let url = format!("{}/api/v3/klines", self.base_url.trim_end_matches('/'));
        let host = base_host(&self.base_url);
        let client = reqwest::blocking::Client::new();
        let resp = client
            .get(&url)
            .query(&[
                ("symbol", symbol.to_string()),
                ("interval", interval.to_string()),
                ("startTime", start_ms.to_string()),
                ("endTime", end_ms.to_string()),
                ("limit", limit.to_string()),
            ])
            .send()
            .map_err(|_| {
                FeedError::Request(format!(
                    "market data host {host} could not be reached; check BINANCE_BASE_URL"
                ))
            })?;
        if let Some(weight) = used_weight_from_response(&resp) {
            LAST_USED_WEIGHT_1M.store(weight, Ordering::Release);
        }
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().unwrap_or_default();
            return Err(FeedError::Http {
                status: status.as_u16().to_string(),
                body,
                retry_after,
            });
        }
        let text = resp.text().map_err(|e| FeedError::BadBody(e.to_string()))?;
        parse_klines(&text)
    }
}

#[cfg(test)]
pub fn fetch_range(
    source: &dyn KlineSource,
    symbol: &str,
    interval: &str,
    start_ms: i64,
    end_ms: i64,
    page_limit: usize,
) -> Result<Vec<Candle>, FeedError> {
    fetch_range_with_page_callback_with_state(
        source,
        symbol,
        interval,
        start_ms,
        end_ms,
        page_limit,
        &BINANCE_BAN,
        |_| Ok(()),
    )
}

#[allow(clippy::too_many_arguments)]
fn fetch_range_with_page_callback_with_state(
    source: &dyn KlineSource,
    symbol: &str,
    interval: &str,
    start_ms: i64,
    end_ms: i64,
    page_limit: usize,
    state: &RateLimitState,
    mut on_page: impl FnMut(&[Candle]) -> Result<(), FeedError>,
) -> Result<Vec<Candle>, FeedError> {
    validate_symbol(symbol)?;
    let step = interval_ms(interval).ok_or_else(|| FeedError::BadInterval(interval.to_string()))?;
    let start_ms = start_ms - start_ms.rem_euclid(step);
    if page_limit == 0 {
        return Err(FeedError::BadPageLimit);
    }
    let mut all: Vec<Candle> = Vec::new();
    let mut next_start = start_ms;
    loop {
        let started_at = now_ms();
        ensure_not_rate_limited(state, started_at)?;
        let page = match source.fetch(symbol, interval, next_start, end_ms, page_limit) {
            Ok(page) => page,
            Err(error) => return record_ban(error, state, started_at),
        };
        if page.is_empty() {
            break;
        }
        on_page(&page)?;
        let n = page.len();
        let last_ts = page.last().map(|c| c.ts).unwrap_or(next_start);
        all.extend(page);
        if n < page_limit {
            break;
        }
        if last_ts >= end_ms {
            break;
        }
        let next = last_ts.checked_add(step).ok_or(FeedError::Overflow)?;
        if next <= next_start {
            return Err(FeedError::NoAdvance);
        }
        next_start = next;
        if all.len() > 1_000_000 {
            return Err(FeedError::TooMany);
        }
        thread::sleep(Duration::from_millis(PAGE_PAUSE_MS));
    }
    let mut filtered: Vec<Candle> = all
        .into_iter()
        .filter(|c| c.ts >= start_ms && c.ts <= end_ms)
        .collect();
    filtered.sort_by_key(|c| c.ts);
    filtered.dedup_by_key(|c| c.ts);
    let filtered = drop_unclosed(filtered, step, now_ms());
    validate_candles(&filtered)?;
    Ok(filtered)
}

fn cache_path(cache_dir: &Path, symbol: &str, interval: &str) -> std::path::PathBuf {
    cache_dir.join(format!("{symbol}_{interval}.csv"))
}

pub(crate) fn read_cache_file(path: &Path) -> Result<Vec<Candle>, FeedError> {
    let text = std::fs::read_to_string(path).map_err(|e| FeedError::BadRead(e.to_string()))?;
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if idx == 0 {
            continue;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() != 5 {
            return Err(FeedError::BadCacheRow(idx, parts.len()));
        }
        let ts: i64 = parts[0]
            .parse()
            .map_err(|_| FeedError::BadCacheTs(idx, parts[0].to_string()))?;
        let open: f64 = parts[1]
            .parse()
            .map_err(|_| FeedError::BadCacheOpen(idx, parts[1].to_string()))?;
        let high: f64 = parts[2]
            .parse()
            .map_err(|_| FeedError::BadCacheHigh(idx, parts[2].to_string()))?;
        let low: f64 = parts[3]
            .parse()
            .map_err(|_| FeedError::BadCacheLow(idx, parts[3].to_string()))?;
        let close: f64 = parts[4]
            .parse()
            .map_err(|_| FeedError::BadCacheClose(idx, parts[4].to_string()))?;
        out.push(Candle {
            ts,
            open,
            high,
            low,
            close,
        });
    }
    out.sort_by_key(|c| c.ts);
    out.dedup_by_key(|c| c.ts);
    Ok(out)
}

pub(crate) fn write_cache_file(path: &Path, candles: &[Candle]) -> Result<(), FeedError> {
    use std::fmt::Write as _;
    let mut text = String::from("ts,open,high,low,close\n");
    for c in candles {
        writeln!(text, "{},{},{},{},{}", c.ts, c.open, c.high, c.low, c.close)
            .map_err(|e| FeedError::BadFormat(e.to_string()))?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "cache.csv".to_string());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_name = format!("{file_name}.tmp-{}-{nanos}", std::process::id());
    let tmp_path = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => std::path::PathBuf::from(tmp_name),
    };
    if let Err(e) = std::fs::write(&tmp_path, text) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(FeedError::BadWrite(e.to_string()));
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(FeedError::BadWrite(e.to_string()));
    }
    Ok(())
}

pub(crate) fn normalize_candles(candles: &mut Vec<Candle>) {
    candles.sort_by_key(|candle| candle.ts);
    candles.dedup_by_key(|candle| candle.ts);
}

fn persist_cache_page(
    path: &Path,
    cached: &mut Vec<Candle>,
    page: &[Candle],
    start_ms: i64,
    end_ms: i64,
) -> Result<(), FeedError> {
    let mut page: Vec<Candle> = page
        .iter()
        .copied()
        .filter(|candle| candle.ts >= start_ms && candle.ts <= end_ms)
        .collect();
    normalize_candles(&mut page);
    validate_candles(&page)?;
    if page.is_empty() {
        return Ok(());
    }
    let _guard = CACHE_WRITE_LOCK
        .lock()
        .map_err(|error| FeedError::CacheLock(error.to_string()))?;
    let mut merged = read_cache_file(path).unwrap_or_else(|_| cached.clone());
    merged.extend(page);
    normalize_candles(&mut merged);
    validate_candles(&merged)?;
    write_cache_file(path, &merged)?;
    *cached = merged;
    Ok(())
}

fn missing_ranges(cached: &[Candle], start_ms: i64, end_ms: i64, step: i64) -> Vec<(i64, i64)> {
    let (Some(first), Some(last)) = (cached.first(), cached.last()) else {
        return vec![(start_ms, end_ms)];
    };
    let mut ranges = Vec::with_capacity(2);
    if first.ts > start_ms {
        let prefix_end = first.ts.saturating_sub(step).min(end_ms);
        if start_ms <= prefix_end {
            ranges.push((start_ms, prefix_end));
        }
    }
    let suffix_start = last.ts.saturating_add(step).max(start_ms);
    if suffix_start <= end_ms {
        ranges.push((suffix_start, end_ms));
    }
    ranges
}

pub fn load_or_fetch(
    cache_dir: &Path,
    source: &dyn KlineSource,
    symbol: &str,
    interval: &str,
    start_ms: i64,
    end_ms: i64,
) -> Result<Vec<Candle>, FeedError> {
    load_or_fetch_with_state(
        cache_dir,
        source,
        symbol,
        interval,
        start_ms,
        end_ms,
        &BINANCE_BAN,
    )
}

pub fn load_candles(
    cache_dir: &Path,
    source: &dyn KlineSource,
    bundled_dir: Option<&Path>,
    symbol: &str,
    interval: &str,
    start_ms: i64,
    end_ms: i64,
) -> Result<Vec<Candle>, FeedError> {
    match bundled_dir {
        Some(dir) => load_bundled(dir, symbol, interval, start_ms, end_ms),
        None => load_or_fetch(cache_dir, source, symbol, interval, start_ms, end_ms),
    }
}

fn load_bundled(
    dir: &Path,
    symbol: &str,
    interval: &str,
    start_ms: i64,
    end_ms: i64,
) -> Result<Vec<Candle>, FeedError> {
    validate_symbol(symbol)?;
    interval_ms(interval).ok_or_else(|| FeedError::BadInterval(interval.to_string()))?;
    let path = dir.join(format!("{symbol}_{interval}.csv"));
    let candles = if path.exists() {
        read_cache_file(&path)?
    } else {
        return Err(FeedError::Bundled(bundled_available(
            dir,
            &format!("no bundled candles for {symbol} {interval}"),
        )));
    };
    let (Some(first), Some(last)) = (candles.first(), candles.last()) else {
        return Err(FeedError::Bundled(bundled_available(
            dir,
            &format!("no bundled candles for {symbol} {interval}"),
        )));
    };
    if end_ms < first.ts || start_ms > last.ts {
        return Err(FeedError::Bundled(bundled_available(
            dir,
            &format!(
                "{symbol} {interval} covers {} to {}, requested range does not overlap",
                format_utc(first.ts),
                format_utc(last.ts)
            ),
        )));
    }
    let start = start_ms.max(first.ts);
    let end = end_ms.min(last.ts);
    Ok(candles
        .into_iter()
        .filter(|candle| candle.ts >= start && candle.ts <= end)
        .collect())
}

fn bundled_available(dir: &Path, prefix: &str) -> String {
    let mut symbols = Vec::new();
    let mut intervals = Vec::new();
    let mut first: Option<i64> = None;
    let mut last: Option<i64> = None;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("csv") {
                continue;
            }
            let Some((symbol, interval)) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.rsplit_once('_'))
            else {
                continue;
            };
            let Ok(candles) = read_cache_file(&path) else {
                continue;
            };
            let (Some(file_first), Some(file_last)) = (candles.first(), candles.last()) else {
                continue;
            };
            if !symbols.iter().any(|known| known == symbol) {
                symbols.push(symbol.to_string());
            }
            if !intervals.iter().any(|known| known == interval) {
                intervals.push(interval.to_string());
            }
            first = Some(first.map_or(file_first.ts, |value| value.min(file_first.ts)));
            last = Some(last.map_or(file_last.ts, |value| value.max(file_last.ts)));
        }
    }
    symbols.sort();
    intervals.sort();
    let span = match (first, last) {
        (Some(first), Some(last)) => {
            format!("from {} to {}", format_utc(first), format_utc(last))
        }
        _ => "with no candles".to_string(),
    };
    format!(
        "{prefix}; available symbols: {}; timeframes: {}; data {span}",
        if symbols.is_empty() {
            "none".to_string()
        } else {
            symbols.join(", ")
        },
        if intervals.is_empty() {
            "none".to_string()
        } else {
            intervals.join(", ")
        }
    )
}

fn format_utc(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let secs = ms.rem_euclid(86_400_000) / 1_000;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        secs / 3_600,
        (secs % 3_600) / 60
    )
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + (month <= 2) as i64;
    (year as i32, month, day)
}

fn load_or_fetch_with_state(
    cache_dir: &Path,
    source: &dyn KlineSource,
    symbol: &str,
    interval: &str,
    start_ms: i64,
    end_ms: i64,
    state: &RateLimitState,
) -> Result<Vec<Candle>, FeedError> {
    validate_symbol(symbol)?;
    let step = interval_ms(interval).ok_or_else(|| FeedError::BadInterval(interval.to_string()))?;
    let start_ms = start_ms - start_ms.rem_euclid(step);
    let effective_end = end_ms.min(
        latest_closed_open_ts(now_ms(), step)
            .saturating_add(step)
            .saturating_sub(1),
    );
    if start_ms > effective_end {
        return Ok(Vec::new());
    }
    std::fs::create_dir_all(cache_dir).map_err(|e| FeedError::BadDir(e.to_string()))?;
    let path = cache_path(cache_dir, symbol, interval);
    let mut cached = path
        .exists()
        .then(|| read_cache_file(&path).ok())
        .flatten()
        .unwrap_or_default();
    if let (Some(first), Some(last)) = (cached.first(), cached.last()) {
        if first.ts <= start_ms && last.ts.saturating_add(step) >= effective_end {
            return Ok(cached
                .into_iter()
                .filter(|candle| candle.ts >= start_ms && candle.ts <= effective_end)
                .collect());
        }
    }
    for (missing_start, missing_end) in missing_ranges(&cached, start_ms, effective_end, step) {
        fetch_range_with_page_callback_with_state(
            source,
            symbol,
            interval,
            missing_start,
            missing_end,
            1000,
            state,
            |page| persist_cache_page(&path, &mut cached, page, missing_start, missing_end),
        )?;
    }
    Ok(cached
        .into_iter()
        .filter(|candle| candle.ts >= start_ms && candle.ts <= effective_end)
        .collect())
}

pub fn prewarm_cache(
    cache_dir: &Path,
    source: &dyn KlineSource,
    spec: &PrewarmSpec,
) -> Result<usize, FeedError> {
    let end_ms = now_ms();
    let years_ms = (spec.years as i64).saturating_mul(YEAR_MS);
    let candles = load_or_fetch(
        cache_dir,
        source,
        &spec.symbol,
        &spec.interval,
        end_ms.saturating_sub(years_ms),
        end_ms,
    )?;
    Ok(candles.len())
}

pub fn spawn_prewarm(
    cache_dir: PathBuf,
    source: Arc<dyn KlineSource + Send + Sync>,
    specs: Vec<PrewarmSpec>,
) -> PrewarmState {
    let state = PrewarmState::new(specs.is_empty());
    if specs.is_empty() {
        return state;
    }
    let task_state = state.clone();
    drop(tokio::task::spawn_blocking(move || {
        let mut first_error = None;
        for spec in specs {
            match prewarm_cache(&cache_dir, source.as_ref(), &spec) {
                Ok(count) => println!(
                    "{}",
                    serde_json::json!({
                        "event": "cache_prewarm_complete",
                        "symbol": spec.symbol,
                        "interval": spec.interval,
                        "candles": count,
                    })
                ),
                Err(error) if first_error.is_none() => {
                    first_error = Some(format!("{} {}: {}", spec.symbol, spec.interval, error));
                }
                Err(_) => {}
            }
        }
        let succeeded = first_error.is_none();
        if let Some(message) = first_error {
            task_state.set_error(message.clone());
            eprintln!(
                "{}",
                serde_json::json!({
                    "event": "cache_prewarm_failed",
                    "error": message,
                })
            );
        }
        task_state.done.store(succeeded, Ordering::Release);
    }));
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Barrier,
        },
        time::Duration,
    };

    struct FakeSource {
        data: Vec<Candle>,
        calls: Cell<usize>,
    }

    impl FakeSource {
        fn new(data: Vec<Candle>) -> Self {
            Self {
                data,
                calls: Cell::new(0),
            }
        }
    }

    impl KlineSource for FakeSource {
        fn fetch(
            &self,
            _symbol: &str,
            _interval: &str,
            start_ms: i64,
            end_ms: i64,
            limit: usize,
        ) -> Result<Vec<Candle>, FeedError> {
            self.calls.set(self.calls.get() + 1);
            Ok(self
                .data
                .iter()
                .filter(|c| c.ts >= start_ms && c.ts <= end_ms)
                .take(limit)
                .cloned()
                .collect())
        }
    }

    struct PageSource {
        data: Vec<Candle>,
        calls: AtomicUsize,
        fail_on_call: Option<usize>,
    }

    impl PageSource {
        fn new(data: Vec<Candle>, fail_on_call: Option<usize>) -> Self {
            Self {
                data,
                calls: AtomicUsize::new(0),
                fail_on_call,
            }
        }
    }

    impl KlineSource for PageSource {
        fn fetch(
            &self,
            _symbol: &str,
            _interval: &str,
            start_ms: i64,
            end_ms: i64,
            limit: usize,
        ) -> Result<Vec<Candle>, FeedError> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
            if self.fail_on_call == Some(call) {
                return Err(FeedError::Request("temporary page failure".to_string()));
            }
            Ok(self
                .data
                .iter()
                .filter(|candle| candle.ts >= start_ms && candle.ts <= end_ms)
                .take(limit)
                .copied()
                .collect())
        }
    }

    struct BanSource {
        data: Vec<Candle>,
        calls: AtomicUsize,
        status: &'static str,
        body: &'static str,
        retry_after: Option<&'static str>,
    }

    impl BanSource {
        fn new(
            data: Vec<Candle>,
            status: &'static str,
            body: &'static str,
            retry_after: Option<&'static str>,
        ) -> Self {
            Self {
                data,
                calls: AtomicUsize::new(0),
                status,
                body,
                retry_after,
            }
        }
    }

    impl KlineSource for BanSource {
        fn fetch(
            &self,
            _symbol: &str,
            _interval: &str,
            start_ms: i64,
            end_ms: i64,
            limit: usize,
        ) -> Result<Vec<Candle>, FeedError> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
            if call == 1 {
                return Err(FeedError::Http {
                    status: self.status.to_string(),
                    body: self.body.to_string(),
                    retry_after: self.retry_after.map(str::to_string),
                });
            }
            Ok(self
                .data
                .iter()
                .filter(|candle| candle.ts >= start_ms && candle.ts <= end_ms)
                .take(limit)
                .copied()
                .collect())
        }
    }

    struct BarrierSource {
        data: Vec<Candle>,
        calls: AtomicUsize,
        barrier: Arc<Barrier>,
    }

    impl KlineSource for BarrierSource {
        fn fetch(
            &self,
            _symbol: &str,
            _interval: &str,
            start_ms: i64,
            end_ms: i64,
            limit: usize,
        ) -> Result<Vec<Candle>, FeedError> {
            if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                self.barrier.wait();
            }
            Ok(self
                .data
                .iter()
                .filter(|candle| candle.ts >= start_ms && candle.ts <= end_ms)
                .take(limit)
                .copied()
                .collect())
        }
    }

    fn mk_candle(ts: i64, open: f64) -> Candle {
        Candle {
            ts,
            open,
            high: open + 1.0,
            low: open - 1.0,
            close: open + 0.5,
        }
    }

    fn ten_1m_candles() -> Vec<Candle> {
        (0..10)
            .map(|i| mk_candle(i * 60_000, 100.0 + i as f64))
            .collect()
    }

    #[test]
    fn unreachable_binance_error_names_host_and_configuration_override() {
        let source = BinanceSource {
            base_url: "http://127.0.0.1:1".to_string(),
        };
        let error = source
            .fetch("BTCUSDT", "1h", 1_700_000_000_000, 1_700_003_600_000, 1)
            .expect_err("closed local port");
        let message = error.to_string();
        assert!(message.contains("127.0.0.1"), "{message}");
        assert!(message.contains("BINANCE_BASE_URL"), "{message}");
    }

    #[test]
    fn base_host_omits_credentials_and_path() {
        assert_eq!(
            base_host("https://user:secret@data-api.binance.vision/custom/path"),
            "data-api.binance.vision"
        );
        assert_eq!(base_host("not a url"), "invalid");
    }

    #[test]
    fn parse_klines_two_rows() {
        let json = r#"[
            [1704067200000,"42000.50","42100.00","41900.25","42050.75","12.345",1704070799999,"1",2,3,4,5],
            [1704070800000,"42050.75","42200.00","42000.00","42150.00","8.765",1704074399999,"1",2,3,4,5]
        ]"#;
        let candles = parse_klines(json).expect("parse should succeed");
        assert_eq!(candles.len(), 2);
        assert_eq!(candles[0].ts, 1_704_067_200_000);
        assert!((candles[0].open - 42000.50).abs() < 1e-9);
        assert!((candles[0].high - 42100.00).abs() < 1e-9);
        assert!((candles[0].low - 41900.25).abs() < 1e-9);
        assert!((candles[0].close - 42050.75).abs() < 1e-9);
        assert_eq!(candles[1].ts, 1_704_070_800_000);
        assert!((candles[1].close - 42150.00).abs() < 1e-9);
    }

    #[test]
    fn parse_klines_rejects_bad_rows() {
        let too_few = r#"[[1704067200000,"42000.50"]]"#;
        assert!(parse_klines(too_few).is_err());

        let bad_price = r#"[[1704067200000,"abc","42100.00","41900.00","42050.00","1.0"]]"#;
        assert!(parse_klines(bad_price).is_err());
    }

    #[test]
    fn fetch_range_pages_ten_candles() {
        let data = ten_1m_candles();
        let src = FakeSource::new(data);
        let out = fetch_range(&src, "BTCUSDT", "1m", 0, 9 * 60_000, 3).expect("fetch");
        assert_eq!(out.len(), 10);
        for w in out.windows(2) {
            assert!(w[0].ts < w[1].ts, "not ascending: {:?} >= {:?}", w[0], w[1]);
        }
        let mut ts: Vec<i64> = out.iter().map(|c| c.ts).collect();
        let before = ts.len();
        ts.sort_unstable();
        ts.dedup();
        assert_eq!(before, ts.len(), "duplicates found");
        assert_eq!(src.calls.get(), 4);
    }

    #[test]
    fn fetch_range_drops_out_of_range_and_rejects_unknown_interval() {
        let data = ten_1m_candles();
        let src = FakeSource::new(data);
        let out = fetch_range(&src, "BTCUSDT", "1m", 2 * 60_000, 5 * 60_000, 10).expect("fetch");
        assert_eq!(out.len(), 4);
        for c in &out {
            assert!(
                c.ts >= 2 * 60_000 && c.ts <= 5 * 60_000,
                "out of range: {}",
                c.ts
            );
        }

        let err = fetch_range(&src, "BTCUSDT", "7m", 0, 60_000, 10).unwrap_err();
        assert!(
            err.to_string().contains("7m") || err.to_string().to_lowercase().contains("interval"),
            "{err}"
        );
    }

    #[test]
    fn validate_candles_rejects_bad_data() {
        let bad_ts = vec![mk_candle(2000, 100.0), mk_candle(1000, 100.0)];
        assert!(validate_candles(&bad_ts).is_err());

        let bad_nan = vec![Candle {
            ts: 0,
            open: f64::NAN,
            high: 101.0,
            low: 99.0,
            close: 100.5,
        }];
        assert!(validate_candles(&bad_nan).is_err());

        let bad_hl = vec![Candle {
            ts: 0,
            open: 100.0,
            high: 99.0,
            low: 100.0,
            close: 99.5,
        }];
        assert!(validate_candles(&bad_hl).is_err());
    }

    #[test]
    fn load_or_fetch_caches() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "marketdata_test_{}_{}_{}",
            std::process::id(),
            nanos,
            1
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let data = ten_1m_candles();
        let src = FakeSource::new(data);
        let start = 0;
        let end = 9 * 60_000;
        let first = load_or_fetch(&dir, &src, "BTCUSDT", "1m", start, end).expect("first fetch");
        assert_eq!(first.len(), 10);
        assert!(
            dir.join("BTCUSDT_1m.csv").exists(),
            "cache file not written"
        );
        let calls_after_first = src.calls.get();
        assert!(calls_after_first > 0);

        let second = load_or_fetch(&dir, &src, "BTCUSDT", "1m", start, end).expect("second fetch");
        assert_eq!(second, first);
        assert_eq!(
            src.calls.get(),
            calls_after_first,
            "second call should not hit the source"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cold_fetch_persists_each_page_and_retry_resumes_from_the_cache() {
        let data: Vec<Candle> = (0..2_005)
            .map(|index| mk_candle(index * 60_000, 100.0 + index as f64))
            .collect();
        let end = data.last().expect("fixture candle").ts;
        let dir =
            std::env::temp_dir().join(format!("marketdata_incremental_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let interrupted = PageSource::new(data.clone(), Some(2));

        let failure = load_or_fetch(&dir, &interrupted, "BTCUSDT", "1m", 0, end)
            .expect_err("second page fails");
        assert!(failure.to_string().contains("temporary page failure"));
        let cached = read_cache_file(&dir.join("BTCUSDT_1m.csv")).expect("partial cache");
        assert_eq!(cached.len(), 1_000);
        assert_eq!(cached.last().map(|candle| candle.ts), Some(999 * 60_000));

        let retry = PageSource::new(data, None);
        let candles = load_or_fetch(&dir, &retry, "BTCUSDT", "1m", 0, end)
            .expect("retry fills the remaining pages");
        assert_eq!(candles.len(), 2_005);
        assert_eq!(retry.calls.load(Ordering::Relaxed), 2);
        assert_eq!(candles.first().map(|candle| candle.ts), Some(0));
        assert_eq!(candles.last().map(|candle| candle.ts), Some(end));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ban_418_stops_fetches_and_resumes_after_ban() {
        let state = RateLimitState::new();
        let src = BanSource::new(
            ten_1m_candles(),
            "418",
            "IP banned until 9999999999999.",
            None,
        );
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "marketdata_ban_418_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let first = load_or_fetch_with_state(&dir, &src, "BTCUSDT", "1m", 0, 9 * 60_000, &state)
            .expect_err("418 must fail");
        assert_eq!(src.calls.load(Ordering::Relaxed), 1);
        assert!(first
            .to_string()
            .starts_with("market data is temporarily rate limited, retry after "));
        assert!(first.to_string().ends_with(" UTC"));

        let during_ban =
            load_or_fetch_with_state(&dir, &src, "BTCUSDT", "1m", 0, 9 * 60_000, &state)
                .expect_err("no calls during ban");
        assert_eq!(src.calls.load(Ordering::Relaxed), 1);
        assert!(during_ban
            .to_string()
            .starts_with("market data is temporarily rate limited"));

        state.set_until_ms(now_ms() - 1);
        let resumed = load_or_fetch_with_state(&dir, &src, "BTCUSDT", "1m", 0, 9 * 60_000, &state)
            .expect("resumes after ban");
        assert_eq!(resumed.len(), 10);
        assert_eq!(src.calls.load(Ordering::Relaxed), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ban_429_uses_retry_after_and_does_not_retry_during_ban() {
        let state = RateLimitState::new();
        let src = BanSource::new(ten_1m_candles(), "429", "Too many requests", Some("120"));
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "marketdata_ban_429_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let started = now_ms();

        let first = load_or_fetch_with_state(&dir, &src, "BTCUSDT", "1m", 0, 9 * 60_000, &state)
            .expect_err("429 must fail");
        let expected = format_utc_hhmm(started + 120_000);
        assert_eq!(
            first.to_string(),
            format!("market data is temporarily rate limited, retry after {expected} UTC")
        );
        assert!(state
            .active_until(started + 119_000)
            .is_some_and(|until| until >= started + 120_000));
        assert_eq!(src.calls.load(Ordering::Relaxed), 1);

        let during_ban =
            load_or_fetch_with_state(&dir, &src, "BTCUSDT", "1m", 0, 9 * 60_000, &state)
                .expect_err("no calls during ban");
        assert!(during_ban
            .to_string()
            .starts_with("market data is temporarily rate limited"));
        assert_eq!(src.calls.load(Ordering::Relaxed), 1);

        state.set_until_ms(now_ms() - 1);
        let resumed = load_or_fetch_with_state(&dir, &src, "BTCUSDT", "1m", 0, 9 * 60_000, &state)
            .expect("resumes after ban");
        assert_eq!(resumed.len(), 10);
        assert_eq!(src.calls.load(Ordering::Relaxed), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn prewarm_runs_in_background_and_cache_hits_are_idempotent() {
        let step = 86_400_000_i64;
        let latest_closed = latest_closed_open_ts(now_ms(), step);
        let first = latest_closed - 366 * step;
        let data: Vec<Candle> = (0..=366)
            .map(|index| mk_candle(first + index * step, 100.0 + index as f64))
            .collect();
        let barrier = Arc::new(Barrier::new(2));
        let source = Arc::new(BarrierSource {
            data,
            calls: AtomicUsize::new(0),
            barrier: barrier.clone(),
        });
        let source_for_prewarm: Arc<dyn KlineSource + Send + Sync> = source.clone();
        let dir = std::env::temp_dir().join(format!("marketdata_prewarm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let spec = PrewarmSpec {
            symbol: "BTCUSDT".to_string(),
            interval: "1d".to_string(),
            years: 1,
        };

        let prewarm = spawn_prewarm(dir.clone(), source_for_prewarm, vec![spec.clone()]);
        assert!(!prewarm.is_done());
        barrier.wait();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !prewarm.is_done() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("prewarm completes");

        let calls_after_prewarm = source.calls.load(Ordering::Relaxed);
        assert!(calls_after_prewarm > 0);
        assert!(prewarm_cache(&dir, source.as_ref(), &spec).expect("cache hit") > 0);
        assert_eq!(source.calls.load(Ordering::Relaxed), calls_after_prewarm);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_symbol_accepts_and_rejects() {
        assert!(validate_symbol("BTCUSDT").is_ok());
        assert!(validate_symbol("SOL2USDT").is_ok());
        assert!(validate_symbol("../../x").is_err());
        assert!(validate_symbol("btcusdt").is_err());
        assert!(validate_symbol("BTC/USDT").is_err());
        assert!(validate_symbol("A").is_err());
        let long = "A".repeat(21);
        assert!(validate_symbol(&long).is_err());
    }

    #[test]
    fn invalid_symbol_does_not_call_source() {
        let data = ten_1m_candles();
        let src = FakeSource::new(data);
        let err = fetch_range(&src, "../x", "1m", 0, 9 * 60_000, 10).unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(src.calls.get(), 0);

        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "marketdata_test_invalid_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let src2 = FakeSource::new(ten_1m_candles());
        let err2 = load_or_fetch(&dir, &src2, "../x", "1m", 0, 9 * 60_000).unwrap_err();
        assert!(!err2.to_string().is_empty());
        assert_eq!(src2.calls.get(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_range_aligns_unaligned_start() {
        let data = ten_1m_candles();
        let src_aligned = FakeSource::new(data.clone());
        let src_unaligned = FakeSource::new(data);
        let aligned =
            fetch_range(&src_aligned, "BTCUSDT", "1m", 2 * 60_000, 5 * 60_000, 10).expect("fetch");
        let unaligned = fetch_range(
            &src_unaligned,
            "BTCUSDT",
            "1m",
            2 * 60_000 + 17_000,
            5 * 60_000,
            10,
        )
        .expect("fetch");
        assert_eq!(aligned, unaligned);
    }

    #[test]
    fn load_or_fetch_cache_hit_unaligned_start() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "marketdata_test_unaligned_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let src = FakeSource::new(ten_1m_candles());
        let start = 2 * 60_000 + 17_000;
        let end = 5 * 60_000;
        let first = load_or_fetch(&dir, &src, "BTCUSDT", "1m", start, end).expect("first");
        assert!(!first.is_empty());
        let calls_after_first = src.calls.get();
        assert!(calls_after_first > 0);
        let second = load_or_fetch(&dir, &src, "BTCUSDT", "1m", start, end).expect("second");
        assert_eq!(second, first);
        assert_eq!(
            src.calls.get(),
            calls_after_first,
            "second call should not hit the source"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_unclosed_keeps_closed_and_drops_open() {
        let candles = vec![
            mk_candle(0, 100.0),
            mk_candle(60_000, 101.0),
            mk_candle(120_000, 102.0),
            mk_candle(180_000, 103.0),
        ];
        let kept = drop_unclosed(candles, 60_000, 180_000);
        let ts: Vec<i64> = kept.iter().map(|c| c.ts).collect();
        assert_eq!(ts, vec![0, 60_000, 120_000]);
    }

    #[test]
    fn fetch_range_drops_unclosed_candle() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let step = 60_000;
        let current_ts = now_ms - now_ms.rem_euclid(step);
        let data = vec![mk_candle(0, 100.0), mk_candle(current_ts, 200.0)];
        let src = FakeSource::new(data);
        let out = fetch_range(&src, "BTCUSDT", "1m", 0, current_ts, 10).expect("fetch");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].ts, 0);
    }

    #[test]
    fn find_gaps_detects_missing_candle() {
        let candles: Vec<Candle> = (0..5).map(|i| mk_candle(i * 60_000, 100.0)).collect();
        assert!(find_gaps(&candles, 60_000).is_empty());
        let mut with_hole = candles.clone();
        with_hole.remove(2);
        let gaps = find_gaps(&with_hole, 60_000);
        assert_eq!(gaps, vec![(60_000, 180_000)]);
    }

    #[test]
    fn load_or_fetch_end_now_hits_cache_on_second_call() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let step = 86_400_000_i64;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let latest_closed = (now_ms - now_ms.rem_euclid(step)) - step;
        let data: Vec<Candle> = (0..5)
            .map(|i| mk_candle(latest_closed - (4 - i) * step, 100.0 + i as f64))
            .collect();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "marketdata_test_end_now_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let src = FakeSource::new(data);
        let start = latest_closed - 4 * step;
        let end = now_ms;
        let first = load_or_fetch(&dir, &src, "BTCUSDT", "1d", start, end).expect("first");
        assert_eq!(first.len(), 5);
        let calls_after_first = src.calls.get();
        assert!(calls_after_first > 0);
        let second = load_or_fetch(&dir, &src, "BTCUSDT", "1d", start, end).expect("second");
        assert_eq!(second, first);
        assert_eq!(
            src.calls.get(),
            calls_after_first,
            "second call should not hit the source"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_or_fetch_future_start_returns_empty() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let step = 86_400_000_i64;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let latest_closed = (now_ms - now_ms.rem_euclid(step)) - step;
        let data: Vec<Candle> = (0..5)
            .map(|i| mk_candle(latest_closed - (4 - i) * step, 100.0 + i as f64))
            .collect();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "marketdata_test_future_start_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let src = FakeSource::new(data);
        let start = now_ms + 10 * step;
        let end = start + step;
        let out = load_or_fetch(&dir, &src, "BTCUSDT", "1d", start, end).expect("fetch");
        assert!(out.is_empty());
        assert_eq!(src.calls.get(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_or_fetch_future_end_returns_closed_candles() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let step = 86_400_000_i64;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let latest_closed = (now_ms - now_ms.rem_euclid(step)) - step;
        let data: Vec<Candle> = (0..5)
            .map(|i| mk_candle(latest_closed - (4 - i) * step, 100.0 + i as f64))
            .collect();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "marketdata_test_future_end_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let src = FakeSource::new(data);
        let start = latest_closed - 4 * step;
        let end = now_ms + 10 * step;
        let out = load_or_fetch(&dir, &src, "BTCUSDT", "1d", start, end).expect("fetch");
        assert_eq!(out.len(), 5);
        assert_eq!(out.last().map(|c| c.ts), Some(latest_closed));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_or_fetch_leaves_no_tmp_files() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "marketdata_test_no_tmp_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let src = FakeSource::new(ten_1m_candles());
        let out = load_or_fetch(&dir, &src, "BTCUSDT", "1m", 0, 9 * 60_000).expect("fetch");
        assert_eq!(out.len(), 10);
        assert!(
            dir.join("BTCUSDT_1m.csv").exists(),
            "cache file not written"
        );
        let entries = std::fs::read_dir(&dir).expect("read cache dir");
        for entry in entries {
            let entry = entry.expect("dir entry");
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.contains("tmp"), "tmp file left behind: {name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_or_fetch_empty_fetch_keeps_cache_unchanged() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "marketdata_test_empty_keeps_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let src = FakeSource::new(ten_1m_candles());
        let first = load_or_fetch(&dir, &src, "BTCUSDT", "1m", 0, 9 * 60_000).expect("first fetch");
        assert_eq!(first.len(), 10);
        let cache_path = dir.join("BTCUSDT_1m.csv");
        let before = std::fs::read(&cache_path).expect("read cache file");
        let out =
            load_or_fetch(&dir, &src, "BTCUSDT", "1m", -10 * 60_000, -60_000).expect("empty fetch");
        assert!(out.is_empty(), "expected empty vec, got {}", out.len());
        let after = std::fs::read(&cache_path).expect("read cache file again");
        assert_eq!(before, after, "cache file should be unchanged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn live_fetch_btcusdt_1h() {
        let start = 1_704_067_200_000_i64;
        let step = 3_600_000_i64;
        let end = start + 20 * step - 1;
        let primary = BinanceSource::new();
        let candles = match fetch_range(&primary, "BTCUSDT", "1h", start, end, 1000) {
            Ok(c) => c,
            Err(first_err) => {
                let alt = BinanceSource {
                    base_url: "https://data-api.binance.vision".to_string(),
                };
                fetch_range(&alt, "BTCUSDT", "1h", start, end, 1000).unwrap_or_else(|e| {
                    panic!("live fetch failed via both hosts: {first_err} / {e}")
                })
            }
        };
        assert_eq!(
            candles.len(),
            20,
            "expected 20 candles, got {}",
            candles.len()
        );
        validate_candles(&candles).expect("live candles should validate");
    }
}
