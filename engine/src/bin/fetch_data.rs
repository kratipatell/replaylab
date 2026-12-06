#[allow(dead_code)]
#[path = "../feeds.rs"]
mod feeds;
#[allow(dead_code)]
#[path = "../types.rs"]
mod types;

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::types::Candle;

const BASE: &str = "https://data.binance.vision/data/spot";
const SYMBOLS: [&str; 3] = ["BTCUSDT", "ETHUSDT", "SOLUSDT"];
const INTERVALS: [&str; 3] = ["1h", "4h", "1d"];
const DAY_MS: i64 = 86_400_000;
const MAX_TRIES: u32 = 4;
const PAUSE_MS: u64 = 150;

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    if std::env::var_os("RENDER").is_some() || std::env::var_os("RENDER_SERVICE_ID").is_some() {
        return Err("refusing to run on Render: this is a laptop-only tool".to_string());
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out_dir = root.join("data");
    let zip_dir = root.join(".cache/bulk");
    fs::create_dir_all(&out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;
    fs::create_dir_all(&zip_dir).map_err(|e| format!("create {}: {e}", zip_dir.display()))?;

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent("replaylab-fetch-data/0.1")
        .build()
        .map_err(|e| format!("http client: {e}"))?;

    let today = now_ms().div_euclid(DAY_MS);
    let (year, month, day) = civil_from_days(today);
    let start_year = year - 5;
    let start_day = days_from_civil(start_year, month, day.min(days_in_month(start_year, month)));
    let start_ms = start_day * DAY_MS;
    let end_ms = today * DAY_MS;

    let mut reports = Vec::new();
    for symbol in SYMBOLS {
        for interval in INTERVALS {
            let step = feeds::interval_ms(interval).ok_or("unknown interval")?;
            let mut candles = Vec::new();
            let mut raw_rows = 0usize;

            println!("fetching {symbol} {interval}");
            let mut fetcher = Fetcher::new(&client, start_ms, end_ms);
            let start_index = start_year * 12 + month as i32 - 1;
            let current_index = year * 12 + month as i32 - 1;
            // Full months only; the current month is fetched day by day below.
            for index in start_index..current_index {
                let y = index.div_euclid(12) as i32;
                let m = index.rem_euclid(12) as u32 + 1;
                let (name, url) = monthly_file(symbol, interval, y, m);
                let path = zip_dir.join(symbol).join(interval).join(&name);
                if fetcher.try_fetch(&name, &url, &path, &mut candles, &mut raw_rows)? {
                    continue;
                }
                eprintln!("  missing {name} (404), falling back to {y:04}-{m:02} daily files");
                let first = days_from_civil(y, m, 1).max(start_day);
                let last = days_from_civil(y, m, days_in_month(y, m)).min(today - 1);
                for day in first..=last {
                    let (dy, dm, dd) = civil_from_days(day);
                    let (name, url) = daily_file(symbol, interval, dy, dm, dd);
                    let path = zip_dir.join(symbol).join(interval).join(&name);
                    if !fetcher.try_fetch(&name, &url, &path, &mut candles, &mut raw_rows)? {
                        eprintln!("  missing {name} (404), skipped");
                    }
                }
            }
            let first_daily = start_day.max(days_from_civil(year, month, 1));
            for day in first_daily..today {
                let (dy, dm, dd) = civil_from_days(day);
                let (name, url) = daily_file(symbol, interval, dy, dm, dd);
                let path = zip_dir.join(symbol).join(interval).join(&name);
                if !fetcher.try_fetch(&name, &url, &path, &mut candles, &mut raw_rows)? {
                    eprintln!("  missing {name} (404), skipped");
                }
            }

            if candles.is_empty() {
                return Err(format!("{symbol} {interval}: no candles downloaded"));
            }
            feeds::normalize_candles(&mut candles);
            feeds::validate_candles(&candles).map_err(|e| format!("{symbol} {interval}: {e}"))?;

            let file = out_dir.join(format!("{symbol}_{interval}.csv"));
            feeds::write_cache_file(&file, &candles)
                .map_err(|e| format!("write {}: {e}", file.display()))?;

            reports.push(Report {
                name: format!("{symbol}_{interval}.csv"),
                rows: candles.len(),
                raw_rows,
                first: candles.first().map(|c| c.ts).unwrap_or(0),
                last: candles.last().map(|c| c.ts).unwrap_or(0),
                bytes: fs::metadata(&file).map(|m| m.len()).unwrap_or(0),
                gaps: feeds::find_gaps(&candles, step),
                step,
                missing: fetcher.missing,
                downloads: fetcher.downloads,
            });
        }
    }

    println!();
    for report in &reports {
        report.print();
    }
    let total: u64 = reports.iter().map(|r| r.bytes).sum();
    println!(
        "\ntotal engine/data: {} ({} bytes) across {} files",
        human(total),
        total,
        reports.len()
    );
    Ok(())
}

struct Report {
    name: String,
    rows: usize,
    raw_rows: usize,
    first: i64,
    last: i64,
    bytes: u64,
    gaps: Vec<(i64, i64)>,
    step: i64,
    missing: usize,
    downloads: usize,
}

impl Report {
    fn print(&self) {
        println!("{}", self.name);
        println!(
            "  rows: {} (duplicates removed: {})",
            self.rows,
            self.raw_rows - self.rows
        );
        println!("  first: {}", fmt_ts(self.first));
        println!("  last:  {}", fmt_ts(self.last));
        println!("  size:  {} ({} bytes)", human(self.bytes), self.bytes);
        println!(
            "  sorted with no duplicates: yes  gaps: {}  monthly/daily files missing: {}  downloads: {}",
            if self.gaps.is_empty() {
                "none".to_string()
            } else {
                format!("{}", self.gaps.len())
            },
            self.missing,
            self.downloads
        );
        for (before, after) in self.gaps.iter().take(10) {
            println!(
                "  gap: {} -> {} ({} missing)",
                fmt_ts(*before),
                fmt_ts(*after),
                (after - before) / self.step - 1
            );
        }
        if self.gaps.len() > 10 {
            println!("  ... {} more gaps", self.gaps.len() - 10);
        }
    }
}

fn monthly_file(symbol: &str, interval: &str, year: i32, month: u32) -> (String, String) {
    let name = format!("{symbol}-{interval}-{year:04}-{month:02}.zip");
    let url = format!("{BASE}/monthly/klines/{symbol}/{interval}/{name}");
    (name, url)
}

fn daily_file(symbol: &str, interval: &str, year: i32, month: u32, day: u32) -> (String, String) {
    let name = format!("{symbol}-{interval}-{year:04}-{month:02}-{day:02}.zip");
    let url = format!("{BASE}/daily/klines/{symbol}/{interval}/{name}");
    (name, url)
}

struct Fetcher<'a> {
    client: &'a reqwest::blocking::Client,
    start_ms: i64,
    end_ms: i64,
    missing: usize,
    downloads: usize,
}

impl<'a> Fetcher<'a> {
    fn new(client: &'a reqwest::blocking::Client, start_ms: i64, end_ms: i64) -> Self {
        Self {
            client,
            start_ms,
            end_ms,
            missing: 0,
            downloads: 0,
        }
    }

    fn try_fetch(
        &mut self,
        name: &str,
        url: &str,
        path: &Path,
        candles: &mut Vec<Candle>,
        raw_rows: &mut usize,
    ) -> Result<bool, String> {
        match fetch_zip(self.client, url, path, &mut self.downloads) {
            Ok(()) => {
                let text = read_zip_csv(path)?;
                for candle in parse_binance_csv(&text, name)? {
                    if candle.ts >= self.start_ms && candle.ts < self.end_ms {
                        candles.push(candle);
                        *raw_rows += 1;
                    }
                }
                Ok(true)
            }
            Err(FetchError::Missing) => {
                self.missing += 1;
                Ok(false)
            }
            Err(FetchError::Other(message)) => Err(format!("{name}: {message}")),
        }
    }
}

enum FetchError {
    Missing,
    Other(String),
}

fn fetch_zip(
    client: &reqwest::blocking::Client,
    url: &str,
    path: &Path,
    downloads: &mut usize,
) -> Result<(), FetchError> {
    if zip_ok(path) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| FetchError::Other(format!("{e}")))?;
    }
    let mut backoff = 400u64;
    let mut last = String::new();
    for attempt in 0..MAX_TRIES {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(backoff));
            backoff = (backoff * 2).min(8_000);
        }
        match client.get(url).send() {
            Ok(response) if response.status().as_u16() == 404 => return Err(FetchError::Missing),
            Ok(response) if response.status().is_success() => {
                let bytes = response
                    .bytes()
                    .map_err(|e| FetchError::Other(format!("read body: {e}")))?;
                let tmp = path.with_extension(format!("zip.tmp-{}", std::process::id()));
                fs::write(&tmp, &bytes).map_err(|e| FetchError::Other(format!("write: {e}")))?;
                fs::rename(&tmp, path).map_err(|e| {
                    let _ = fs::remove_file(&tmp);
                    FetchError::Other(format!("rename: {e}"))
                })?;
                *downloads += 1;
                thread::sleep(Duration::from_millis(PAUSE_MS));
                return Ok(());
            }
            Ok(response) => last = format!("HTTP {}", response.status()),
            Err(e) => last = e.to_string(),
        }
    }
    Err(FetchError::Other(format!(
        "download failed after {MAX_TRIES} tries: {last}"
    )))
}

fn zip_ok(path: &Path) -> bool {
    File::open(path)
        .ok()
        .and_then(|file| zip::ZipArchive::new(file).ok())
        .map(|archive| !archive.is_empty())
        .unwrap_or(false)
}

fn read_zip_csv(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut entry = archive
        .by_index(0)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut text = String::new();
    entry
        .read_to_string(&mut text)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(text)
}

fn parse_binance_csv(text: &str, source: &str) -> Result<Vec<Candle>, String> {
    let mut out = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut cols = line.split(',');
        let raw = cols.next().unwrap_or("").trim();
        let ts = match raw.parse::<i64>() {
            Ok(value) => value,
            Err(_) if index == 0 => continue,
            Err(_) => {
                return Err(format!(
                    "{source}: line {}: bad timestamp {raw:?}",
                    index + 1
                ))
            }
        };
        let ts = if ts >= 100_000_000_000_000 {
            ts / 1_000
        } else {
            ts
        };
        let mut price = |field: &str| -> Result<f64, String> {
            let value = cols.next().unwrap_or("").trim();
            value
                .parse::<f64>()
                .map_err(|_| format!("{source}: line {}: bad {field} {value:?}", index + 1))
        };
        let open = price("open")?;
        let high = price("high")?;
        let low = price("low")?;
        let close = price("close")?;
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

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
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

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = year as i64 - (month <= 2) as i64;
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

fn fmt_ts(ms: i64) -> String {
    let days = ms.div_euclid(DAY_MS);
    let secs = ms.rem_euclid(DAY_MS) / 1_000;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC ({ms})",
        secs / 3_600,
        (secs % 3_600) / 60
    )
}

fn human(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.2} MiB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{:.1} KiB", bytes as f64 / 1_024.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Binance outage: 2023-03-24 13:00 UTC is missing for every symbol.
    const KNOWN_OUTAGE: (i64, i64) = (1_679_659_200_000, 1_679_666_400_000);

    #[test]
    fn bundled_files_have_no_unexpected_gaps() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
        let mut checked = 0;
        for symbol in SYMBOLS {
            for interval in INTERVALS {
                let path = dir.join(format!("{symbol}_{interval}.csv"));
                let Ok(candles) = feeds::read_cache_file(&path) else {
                    continue;
                };
                let step = feeds::interval_ms(interval).expect("known interval");
                for (before, after) in feeds::find_gaps(&candles, step) {
                    let outage = interval == "1h" && (before, after) == KNOWN_OUTAGE;
                    assert!(
                        outage,
                        "{}: unexpected gap {} -> {}",
                        path.display(),
                        fmt_ts(before),
                        fmt_ts(after)
                    );
                }
                checked += 1;
            }
        }
        assert_eq!(
            checked,
            SYMBOLS.len() * INTERVALS.len(),
            "missing bundled data files in {}",
            dir.display()
        );
    }
}
