use std::collections::{BTreeMap, HashMap};
use std::io;

use rusqlite::{Connection, Statement, params};
use serde::Serialize;
use serde_json::{Value, json};

use super::tokens::Breakdown;
use crate::application_wire::invalid;

const DAY: i64 = 86_400_000;

struct Query<'a> {
    source: &'a str,
    start: String,
    end: String,
    start_ms: i64,
    aggregation: Aggregation,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Aggregation {
    Raw,
    Minute,
    Hour,
    Day,
}

impl Aggregation {
    /// Resolves the granularity used by the desktop history chart.
    fn parse(value: &Value, duration: i64) -> io::Result<Self> {
        match value.as_str().unwrap_or("auto") {
            "raw" => Ok(Self::Raw),
            "minute" => Ok(Self::Minute),
            "hour" => Ok(Self::Hour),
            "day" => Ok(Self::Day),
            "auto" if duration <= DAY => Ok(Self::Raw),
            "auto" if duration <= 7 * DAY => Ok(Self::Minute),
            "auto" if duration <= 90 * DAY => Ok(Self::Hour),
            "auto" => Ok(Self::Day),
            other => Err(invalid(&format!(
                "Unsupported usage history aggregation: {other}"
            ))),
        }
    }

    /// Returns the public resolved granularity.
    fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Minute => "minute",
            Self::Hour => "hour",
            Self::Day => "day",
        }
    }

    /// Places a point in its UTC bucket without crossing the requested start.
    fn bucket(self, observed: i64, start: i64) -> i64 {
        let size = match self {
            Self::Raw => return observed.max(start),
            Self::Minute => 60_000,
            Self::Hour => 3_600_000,
            Self::Day => DAY,
        };
        (observed.div_euclid(size) * size).max(start)
    }
}

/// Aggregates existing snapshots from the selected source within one consistent read.
pub(super) fn read(database: &Connection, request: &Value, has_cache: bool) -> io::Result<Value> {
    let source = request["sourceId"]
        .as_str()
        .map(str::trim)
        .filter(|source| !source.is_empty())
        .ok_or_else(|| invalid("A source is required to read usage history."))?;
    let (start, start_ms) = date(database, &request["from"])?;
    let (end, end_ms) = date(database, &request["to"])?;
    if end_ms <= start_ms {
        return Err(invalid(
            "Usage history end date must be after its start date.",
        ));
    }
    let aggregation = Aggregation::parse(&request["aggregation"], end_ms - start_ms)?;
    let query = Query {
        source,
        start,
        end,
        start_ms,
        aggregation,
    };
    let (mut tokens, mut rates) = (Vec::new(), Vec::new());
    if has_cache {
        let mut clock = database
            .prepare("SELECT strftime('%Y-%m-%dT%H:%M:%fZ',?1 / 1000.0,'unixepoch')")
            .map_err(io::Error::other)?;
        tokens = token_points(database, &mut clock, &query).map_err(io::Error::other)?;
        rates = rate_series(database, &mut clock, &query).map_err(io::Error::other)?;
    }
    Ok(
        json!({"sourceId":query.source,"from":query.start,"to":query.end,"aggregation":aggregation.name(),
        "rateLimits":rates,"hasPartialTokenData":tokens.iter().any(|point| point.is_partial),"tokens":tokens}),
    )
}

/// Normalizes ISO timestamps before binding them against existing UTC indexes.
fn date(database: &Connection, raw: &Value) -> io::Result<(String, i64)> {
    let Some(raw) = raw.as_str() else {
        return Err(invalid("Usage history dates must be valid ISO timestamps."));
    };
    let (iso, millis) = database.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%fZ',?1),CAST(round(unixepoch(?1,'subsec') * 1000) AS INTEGER)",
        [raw], |row| Ok((row.get::<_,Option<String>>(0)?,row.get::<_,Option<i64>>(1)?)),
    ).map_err(io::Error::other)?;
    iso.zip(millis)
        .ok_or_else(|| invalid("Usage history dates must be valid ISO timestamps."))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TokenPoint {
    observed_at: String,
    instant: Breakdown,
    cumulative: Breakdown,
    is_partial: bool,
}

struct Delta {
    instant: Breakdown,
    partial: bool,
}

/// Subtracts each thread's own baseline and accumulates the visible period from zero.
fn token_points(
    database: &Connection,
    clock: &mut Statement<'_>,
    query: &Query,
) -> rusqlite::Result<Vec<TokenPoint>> {
    let mut statement = database.prepare(
        "WITH candidates AS (
           SELECT id,ROW_NUMBER() OVER (PARTITION BY thread_id ORDER BY observed_at DESC,id DESC) AS position
           FROM thread_token_usage_snapshots WHERE source_id=?1 AND observed_at < ?2
         ), relevant AS (
           SELECT id FROM thread_token_usage_snapshots WHERE source_id=?1 AND observed_at>=?2 AND observed_at<?3
           UNION ALL SELECT id FROM candidates WHERE position=1
         )
         SELECT t.observed_at,CAST(round(unixepoch(t.observed_at,'subsec') * 1000) AS INTEGER),t.thread_id,
            t.total_total_tokens,t.total_input_tokens,t.total_cached_input_tokens,t.total_output_tokens,
            t.total_reasoning_output_tokens
         FROM relevant r JOIN thread_token_usage_snapshots t ON t.id=r.id
         ORDER BY t.observed_at,t.id LIMIT 200000",
    )?;
    let mut rows = statement.query(params![query.source, query.start, query.end])?;
    let mut previous = HashMap::new();
    let mut points = Vec::new();
    let mut grouped: BTreeMap<i64, Delta> = BTreeMap::new();
    let mut cumulative = Breakdown::default();
    while let Some(row) = rows.next()? {
        let Some(observed) = row.get::<_, Option<i64>>(1)? else {
            continue;
        };
        let thread: String = row.get(2)?;
        let current = Breakdown([
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
            row.get(7)?,
        ]);
        let before = previous.insert(thread, current);
        if observed < query.start_ms {
            continue;
        }
        let (instant, partial) = current.delta(before);
        if query.aggregation == Aggregation::Raw {
            cumulative.add(instant);
            points.push(TokenPoint {
                observed_at: row.get(0)?,
                instant,
                cumulative,
                is_partial: partial,
            });
        } else {
            let time = query.aggregation.bucket(observed, query.start_ms);
            let bucket = grouped.entry(time).or_insert(Delta {
                instant: Breakdown::default(),
                partial: false,
            });
            bucket.instant.add(instant);
            bucket.partial |= partial;
        }
    }
    for (time, delta) in grouped {
        cumulative.add(delta.instant);
        points.push(TokenPoint {
            observed_at: clock.query_row([time], |row| row.get(0))?,
            instant: delta.instant,
            cumulative,
            is_partial: delta.partial,
        });
    }
    Ok(points)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
enum Window {
    Primary,
    Secondary,
}

impl Window {
    /// Matches the persisted name for the selected window.
    fn key(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Series {
    limit_id: Option<String>,
    limit_name: Option<String>,
    window: Window,
    label: &'static str,
    points: Vec<RatePoint>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RatePoint {
    observed_at: String,
    used_percent: f64,
    remaining_percent: f64,
}

/// Reuses the last known quota at the start and the last observation in each later bucket.
fn rate_series(
    database: &Connection,
    clock: &mut Statement<'_>,
    query: &Query,
) -> rusqlite::Result<Vec<Series>> {
    let mut statement = database.prepare(
        "WITH baseline AS (
           SELECT id,observed_at,payload_json FROM usage_rate_limit_snapshots
           WHERE source_id=?1 AND observed_at < ?2 ORDER BY observed_at DESC,id DESC LIMIT 1
         )
         SELECT CAST(round(unixepoch(observed_at,'subsec') * 1000) AS INTEGER),payload_json
         FROM (
           SELECT id,observed_at,payload_json FROM usage_rate_limit_snapshots
           WHERE source_id=?1 AND observed_at>=?2 AND observed_at<?3
           UNION ALL SELECT * FROM baseline
         ) ORDER BY observed_at,id LIMIT 100000",
    )?;
    let mut rows = statement.query(params![query.source, query.start, query.end])?;
    let mut series: BTreeMap<(Option<String>, Window), Series> = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let Some(observed) = row.get::<_, Option<i64>>(0)? else {
            continue;
        };
        let payload: String = row.get(1)?;
        let Ok(payload) = serde_json::from_str::<Value>(&payload) else {
            continue;
        };
        let time = query.aggregation.bucket(observed, query.start_ms);
        let observed_at: String = clock.query_row([time], |row| row.get(0))?;
        for limit in payload["mapped"]["limits"].as_array().into_iter().flatten() {
            for window in [Window::Primary, Window::Secondary] {
                add_quota_point(&mut series, limit, window, &observed_at, query.aggregation);
            }
        }
    }
    let mut ordered: Vec<_> = series.into_values().collect();
    ordered.sort_by(|left, right| {
        let left_id = left.limit_id.as_deref().unwrap_or_default();
        let right_id = right.limit_id.as_deref().unwrap_or_default();
        left_id
            .to_lowercase()
            .cmp(&right_id.to_lowercase())
            .then_with(|| left.window.cmp(&right.window))
    });
    Ok(ordered)
}

/// Skips malformed historical windows and updates the current bucket or appends a raw point.
fn add_quota_point(
    series: &mut BTreeMap<(Option<String>, Window), Series>,
    limit: &Value,
    window: Window,
    observed_at: &str,
    aggregation: Aggregation,
) {
    let value = &limit[window.key()];
    let Some((used, remaining)) = value["usedPercent"]
        .as_f64()
        .zip(value["remainingPercent"].as_f64())
    else {
        return;
    };
    let id = crate::native_profile::string(&limit["limitId"]).map(str::to_owned);
    let series = series
        .entry((id.clone(), window))
        .or_insert_with(|| Series {
            limit_id: id,
            limit_name: crate::native_profile::string(&limit["limitName"]).map(str::to_owned),
            window,
            label: match value["label"].as_str() {
                Some("5h") => "5h",
                Some("weekly") => "weekly",
                _ => "usage",
            },
            points: Vec::new(),
        });
    let point = RatePoint {
        observed_at: observed_at.to_owned(),
        used_percent: used.clamp(0.0, 100.0),
        remaining_percent: remaining.clamp(0.0, 100.0),
    };
    if aggregation != Aggregation::Raw
        && let Some(previous) = series
            .points
            .last_mut()
            .filter(|previous| previous.observed_at == observed_at)
    {
        *previous = point;
    } else {
        series.points.push(point);
    }
}
