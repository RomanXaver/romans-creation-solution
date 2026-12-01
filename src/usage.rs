use std::path::Path;

use agent_client_protocol::v1::schema as acp;
use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::store::{read_optional, write_json};

const RATE_LIMIT_META_KEY: &str = "_claude/rateLimit";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LimitWindow {
    FiveHour,
    SevenDay,
    SevenDayOpus,
    SevenDaySonnet,
    #[serde(other)]
    Other,
}

impl LimitWindow {
    pub fn label(self) -> &'static str {
        match self {
            Self::FiveHour => "5h",
            Self::SevenDay => "7d",
            Self::SevenDayOpus => "7d opus",
            Self::SevenDaySonnet => "7d sonnet",
            Self::Other => "limit",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LimitStatus {
    Allowed,
    AllowedWarning,
    Rejected,
}

impl LimitStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::AllowedWarning => "warning",
            Self::Rejected => "rejected",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimit {
    pub window: LimitWindow,
    pub status: LimitStatus,
    pub percent: Option<u8>,
    pub resets_at: Option<u64>,
    pub reported_at: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitInfo {
    status: LimitStatus,
    resets_at: Option<u64>,
    rate_limit_type: Option<LimitWindow>,
    utilization: Option<f64>,
}

pub fn reported_limit(update: &acp::SessionUpdate, now: u64) -> Option<RateLimit> {
    let acp::SessionUpdate::UsageUpdate(usage) = update else {
        return None;
    };
    let info = usage.meta.as_ref()?.get(RATE_LIMIT_META_KEY)?;
    let info: RateLimitInfo = match serde_json::from_value(info.clone()) {
        Ok(info) => info,
        Err(error) => {
            log::warn!("ignoring a rate limit the agent reported: {error}");
            return None;
        }
    };
    Some(RateLimit {
        window: info.rate_limit_type.unwrap_or(LimitWindow::Other),
        status: info.status,
        percent: info
            .utilization
            .map(|fraction| (fraction * 100.0).round().clamp(0.0, 100.0) as u8),
        resets_at: info.resets_at,
        reported_at: now,
    })
}

pub fn load_limit(path: &Path) -> Option<RateLimit> {
    let text = match read_optional(path) {
        Ok(text) => text?,
        Err(error) => {
            log::warn!("could not read the usage limit: {error:#}");
            return None;
        }
    };
    serde_json::from_str(&text)
        .inspect_err(|error| log::warn!("{} is damaged: {error}", path.display()))
        .ok()
}

pub fn save_limit(path: &Path, limit: &RateLimit) -> Result<()> {
    write_json(path, limit)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Low,
    Medium,
    High,
}

pub fn level(percent: u8) -> Level {
    match percent {
        80.. => Level::High,
        50.. => Level::Medium,
        _ => Level::Low,
    }
}

pub const BAR_CELLS: usize = 10;

pub fn filled_cells(percent: u8) -> usize {
    let percent = usize::from(percent.min(100));
    let filled = (percent * BAR_CELLS + 50) / 100;
    if percent > 0 { filled.max(1) } else { filled }
}

pub fn context_percent(used: u64, size: u64) -> Option<u8> {
    if size == 0 {
        return None;
    }
    let percent = (used as f64 * 100.0 / size as f64).round().min(100.0);
    Some(percent as u8)
}

pub fn percent_text(percent: u8) -> String {
    format!("{percent}%")
}

pub fn tokens_text(tokens: u64) -> String {
    match tokens {
        1_000_000.. => format!("{:.1}M", tokens as f64 / 1_000_000.0),
        1_000.. => format!("{:.0}k", tokens as f64 / 1_000.0),
        _ => tokens.to_string(),
    }
}

pub fn clock_text(unix: u64, utc_offset: i64) -> String {
    let minutes_of_day = (unix as i64 + utc_offset).rem_euclid(86_400) / 60;
    format!("{:02}:{:02}", minutes_of_day / 60, minutes_of_day % 60)
}

pub fn local_clock_text(unix: u64) -> String {
    clock_text(unix, local_utc_offset(unix))
}

fn local_utc_offset(unix: u64) -> i64 {
    let time = unix as libc::time_t;
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&time, &mut parts) }.is_null() {
        return 0;
    }
    parts.tm_gmtoff
}

pub fn age_text(reported_at: u64, now: u64) -> String {
    let seconds = now.saturating_sub(reported_at);
    match seconds {
        0..60 => "just now".to_string(),
        60..3_600 => format!("{} min ago", seconds / 60),
        3_600..86_400 => format!("{} h ago", seconds / 3_600),
        _ => format!("{} d ago", seconds / 86_400),
    }
}

pub fn model_label(model: &str) -> String {
    let parts: Vec<&str> = model
        .split('-')
        .filter(|part| *part != "claude" && !is_date(part))
        .collect();
    let Some(family) = parts
        .iter()
        .find(|part| part.chars().all(|c| c.is_ascii_alphabetic()))
    else {
        return model.to_string();
    };
    let version: Vec<&str> = parts
        .iter()
        .copied()
        .filter(|part| part.chars().all(|c| c.is_ascii_digit()))
        .collect();
    let mut chars = family.chars();
    let family: String = chars
        .next()
        .map(|first| first.to_ascii_uppercase())
        .into_iter()
        .chain(chars)
        .collect();
    if version.is_empty() {
        return family;
    }
    format!("{family} {}", version.join("."))
}

fn is_date(part: &str) -> bool {
    part.len() == 8 && part.chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NOW: u64 = 1_764_523_800;

    fn usage_update(meta: serde_json::Value) -> acp::SessionUpdate {
        serde_json::from_value(json!({
            "sessionUpdate": "usage_update",
            "used": 62000,
            "size": 200000,
            "_meta": meta
        }))
        .unwrap()
    }

    #[test]
    fn a_rate_limit_event_gives_the_window_percent_reset_and_status() {
        let update = usage_update(json!({
            "_claude/rateLimit": {
                "status": "allowed_warning",
                "resetsAt": 1_764_527_400,
                "rateLimitType": "five_hour",
                "utilization": 0.42,
                "isUsingOverage": false
            },
            "_claude/model": "claude-opus-4-5-20251101"
        }));

        assert_eq!(
            reported_limit(&update, NOW),
            Some(RateLimit {
                window: LimitWindow::FiveHour,
                status: LimitStatus::AllowedWarning,
                percent: Some(42),
                resets_at: Some(1_764_527_400),
                reported_at: NOW,
            })
        );
    }

    #[test]
    fn a_limit_without_utilization_has_no_percent() {
        let update = usage_update(json!({
            "_claude/rateLimit": { "status": "rejected", "rateLimitType": "seven_day_opus" }
        }));

        let limit = reported_limit(&update, NOW).unwrap();

        assert_eq!(limit.percent, None);
        assert_eq!(limit.status, LimitStatus::Rejected);
        assert_eq!(limit.window.label(), "7d opus");
    }

    #[test]
    fn an_unknown_window_still_gives_a_limit() {
        let update = usage_update(json!({
            "_claude/rateLimit": { "status": "allowed", "rateLimitType": "overage" }
        }));

        assert_eq!(
            reported_limit(&update, NOW).map(|limit| limit.window),
            Some(LimitWindow::Other)
        );
    }

    #[test]
    fn a_usage_update_without_a_rate_limit_gives_none() {
        let update = usage_update(json!({ "_claude/model": "claude-opus-4-5" }));

        assert_eq!(reported_limit(&update, NOW), None);
        assert_eq!(
            reported_limit(
                &acp::SessionUpdate::UsageUpdate(acp::UsageUpdate::new(1, 2)),
                NOW
            ),
            None
        );
    }

    fn limit() -> RateLimit {
        RateLimit {
            window: LimitWindow::SevenDay,
            status: LimitStatus::Allowed,
            percent: Some(31),
            resets_at: Some(1_764_527_400),
            reported_at: NOW,
        }
    }

    #[test]
    fn a_saved_limit_loads_back_equal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");

        save_limit(&path, &limit()).unwrap();

        assert_eq!(load_limit(&path), Some(limit()));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_missing_or_broken_file_gives_no_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        assert_eq!(load_limit(&path), None);

        std::fs::write(&path, "{ not json").unwrap();

        assert_eq!(load_limit(&path), None);
    }

    #[test]
    fn percent_and_reset_read_like_the_status_line() {
        assert_eq!(percent_text(42), "42%");
        assert_eq!(clock_text(NOW, 0), "17:30");
        assert_eq!(clock_text(NOW, 3_600), "18:30");
        assert_eq!(clock_text(NOW, -18 * 3_600), "23:30");
    }

    #[test]
    fn the_age_grows_from_just_now_to_minutes_hours_and_days() {
        assert_eq!(age_text(NOW, NOW + 59), "just now");
        assert_eq!(age_text(NOW, NOW + 12 * 60 + 30), "12 min ago");
        assert_eq!(age_text(NOW, NOW + 3 * 3_600 + 5), "3 h ago");
        assert_eq!(age_text(NOW, NOW + 2 * 86_400), "2 d ago");
        assert_eq!(age_text(NOW + 10, NOW), "just now");
    }

    #[test]
    fn tokens_read_in_k_and_m() {
        assert_eq!(tokens_text(950), "950");
        assert_eq!(tokens_text(62_000), "62k");
        assert_eq!(tokens_text(200_000), "200k");
        assert_eq!(tokens_text(1_000_000), "1.0M");
    }

    #[test]
    fn context_percent_is_rounded_and_needs_a_size() {
        assert_eq!(context_percent(62_000, 200_000), Some(31));
        assert_eq!(context_percent(1, 0), None);
    }

    #[test]
    fn the_level_is_low_under_50_medium_under_80_and_high_from_80() {
        assert_eq!(level(49), Level::Low);
        assert_eq!(level(50), Level::Medium);
        assert_eq!(level(79), Level::Medium);
        assert_eq!(level(80), Level::High);
    }

    #[test]
    fn the_bar_fills_cells_like_the_status_line() {
        assert_eq!(filled_cells(0), 0);
        assert_eq!(filled_cells(1), 1);
        assert_eq!(filled_cells(31), 3);
        assert_eq!(filled_cells(45), 5);
        assert_eq!(filled_cells(100), 10);
    }

    #[test]
    fn the_model_id_reads_as_family_and_version() {
        assert_eq!(model_label("claude-opus-4-5-20251101"), "Opus 4.5");
        assert_eq!(model_label("claude-sonnet-4-5"), "Sonnet 4.5");
        assert_eq!(model_label("claude-opus-4"), "Opus 4");
        assert_eq!(model_label("gpt-5"), "Gpt 5");
        assert_eq!(model_label("42"), "42");
    }
}
