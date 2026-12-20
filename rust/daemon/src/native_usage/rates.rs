use std::io;

use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Number, Value, json};
use sha2::{Digest, Sha256};

use crate::native_profile::{string, timestamp};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Snapshot<'a> {
    source_id: &'a str,
    limits: Vec<Limit<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rate_limit_reset_credits: Option<Value>,
    updated_at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Limit<'a> {
    limit_id: Option<&'a str>,
    limit_name: Option<&'a str>,
    plan_type: Option<&'a str>,
    primary: Option<Window>,
    secondary: Option<Window>,
    credits: Option<Credits<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    label: &'static str,
    used_percent: Number,
    remaining_percent: Number,
    window_duration_mins: Option<Number>,
    resets_at: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Credits<'a> {
    has_credits: bool,
    unlimited: bool,
    balance: Option<&'a str>,
}

impl<'a> Snapshot<'a> {
    /// Maps the complete read response and its optional banked credit balance.
    pub fn from_read(
        database: &Connection,
        source_id: &'a str,
        raw: &'a Value,
    ) -> io::Result<Option<Self>> {
        let mut limits = raw["rateLimitsByLimitId"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, raw)| limit(database, raw, Some(id)))
            .collect::<Vec<_>>();
        if limits.is_empty()
            && let Some(limit) = limit(database, &raw["rateLimits"], None)
        {
            limits.push(limit);
        }
        let resets = &raw["rateLimitResetCredits"];
        let credits = reset_credits(database, resets);
        if limits.is_empty() && credits.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            source_id,
            limits,
            rate_limit_reset_credits: Some(credits.unwrap_or(Value::Null)),
            updated_at: now(database)?,
        }))
    }

    /// Retains only explicitly identified notification limits and the existing Spark correction.
    pub fn from_notification(
        database: &Connection,
        source_id: &'a str,
        raw: &'a Value,
        spark: bool,
    ) -> io::Result<Option<Self>> {
        let Some(mut limit) =
            limit(database, &raw["rateLimits"], None).filter(|limit| limit.limit_id.is_some())
        else {
            return Ok(None);
        };
        if spark {
            limit.limit_id = Some("codex_bengalfox");
        }
        Ok(Some(Self {
            source_id,
            limits: vec![limit],
            rate_limit_reset_credits: None,
            updated_at: now(database)?,
        }))
    }

    /// Atomically deduplicates consecutive snapshots shared with the legacy writer.
    pub fn save(
        &self,
        database: &Connection,
        raw: &Value,
        origin: &str,
        reason: &str,
    ) -> io::Result<()> {
        let mut ordered: Vec<_> = self
            .limits
            .iter()
            .enumerate()
            .map(|(index, limit)| {
                (
                    limit
                        .limit_id
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("__missing__{index}")),
                    limit,
                )
            })
            .collect();
        ordered.sort_by(|(left, _), (right, _)| left.to_lowercase().cmp(&right.to_lowercase()));
        let limits = ordered
            .into_iter()
            .map(|(_, limit)| limit)
            .collect::<Vec<_>>();
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&limits).map_err(io::Error::other)?)
        );
        let archive =
            serde_json::to_string(&json!({"raw":raw,"mapped":self})).map_err(io::Error::other)?;
        database.execute(
            "INSERT INTO usage_rate_limit_snapshots (source_id,observed_at,origin,reason,fingerprint,payload_json)
             SELECT ?1,?2,?3,?4,?5,?6
             WHERE ?5 IS NOT (SELECT fingerprint FROM usage_rate_limit_snapshots
                  WHERE source_id=?1 ORDER BY observed_at DESC,id DESC LIMIT 1)",
            params![self.source_id,self.updated_at,origin,reason,fingerprint,archive],
        ).map(drop).map_err(io::Error::other)
    }
}

/// Projects a nonempty Codex quota object independently of the shape of its windows.
fn limit<'a>(database: &Connection, raw: &'a Value, id: Option<&'a str>) -> Option<Limit<'a>> {
    if raw.as_object()?.is_empty() {
        return None;
    }
    let credits = &raw["credits"];
    let credits = credits
        .as_object()
        .filter(|fields| !fields.is_empty())
        .map(|_| Credits {
            has_credits: credits["hasCredits"] == true,
            unlimited: credits["unlimited"] == true,
            balance: string(&credits["balance"]),
        });
    Some(Limit {
        limit_id: string(&raw["limitId"]).or(id),
        limit_name: string(&raw["limitName"]),
        plan_type: string(&raw["planType"]),
        primary: window(database, &raw["primary"]),
        secondary: window(database, &raw["secondary"]),
        credits,
    })
}

/// Clamps percentages and labels the actual duration of a quota window.
fn window(database: &Connection, raw: &Value) -> Option<Window> {
    let used = raw["usedPercent"].as_f64()?;
    let duration = raw["windowDurationMins"].as_f64();
    let label = match duration {
        Some(duration) if duration <= 6.0 * 60.0 => "5h",
        Some(duration) if duration >= 6.0 * 24.0 * 60.0 => "weekly",
        _ => "usage",
    };
    Some(Window {
        label,
        used_percent: number(used.clamp(0.0, 100.0)),
        remaining_percent: number((100.0 - used).clamp(0.0, 100.0)),
        window_duration_mins: duration.map(number),
        resets_at: timestamp(database, &raw["resetsAt"]),
    })
}

/// Uses integral JSON numbers for whole values so history fingerprints agree with Node.
fn number(value: f64) -> Number {
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        Number::from(value as i64)
    } else {
        Number::from_f64(value).expect("finite JSON rate limit")
    }
}

/// Preserves banked credit IDs, statuses and dates without losing the summary on sparse data.
fn reset_credits(database: &Connection, raw: &Value) -> Option<Value> {
    let count = raw["availableCount"]
        .as_u64()
        .filter(|count| *count <= 9_007_199_254_740_991)?;
    let credits: Option<Vec<_>> = raw["credits"].as_array().map(|credits| {
        credits.iter().filter_map(|credit| {
            let id = string(&credit["id"])?;
            let status = credit["status"].as_str().filter(|status| matches!(*status, "available" | "redeeming" | "redeemed")).unwrap_or("unknown");
            Some(json!({"id":id,"status":status,"resetType":string(&credit["resetType"]).unwrap_or("unknown"),
                "title":string(&credit["title"]),"description":string(&credit["description"]),
                "grantedAt":timestamp(database,&credit["grantedAt"]),"expiresAt":timestamp(database,&credit["expiresAt"])}))
        }).collect()
    });
    Some(json!({"availableCount":count,"credits":credits}))
}

/// Formats the observed time in the shared persisted UTC representation.
pub(super) fn now(database: &Connection) -> io::Result<String> {
    database
        .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
            row.get(0)
        })
        .map_err(io::Error::other)
}
