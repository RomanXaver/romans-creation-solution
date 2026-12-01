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
            Self::SevenDay => "week",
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

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    pub five_hour: Option<RateLimit>,
    pub week: Option<RateLimit>,
}

impl Limits {
    pub fn merge(&mut self, reported: RateLimit) -> bool {
        let Some(slot) = self.slot_mut(reported.window) else {
            return false;
        };
        let changed = slot.is_none_or(|current| {
            RateLimit {
                reported_at: reported.reported_at,
                ..current
            } != reported
        });
        *slot = Some(reported);
        changed
    }

    pub fn windows(&self) -> [(LimitWindow, Option<&RateLimit>); 2] {
        [
            (LimitWindow::FiveHour, self.five_hour.as_ref()),
            (LimitWindow::SevenDay, self.week.as_ref()),
        ]
    }

    fn slot_mut(&mut self, window: LimitWindow) -> Option<&mut Option<RateLimit>> {
        match window {
            LimitWindow::FiveHour => Some(&mut self.five_hour),
            LimitWindow::SevenDay => Some(&mut self.week),
            LimitWindow::SevenDayOpus | LimitWindow::SevenDaySonnet | LimitWindow::Other => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum UsageFile {
    Single(RateLimit),
    Limits(Limits),
}

pub fn load_limits(path: &Path) -> Limits {
    let text = match read_optional(path) {
        Ok(Some(text)) => text,
        Ok(None) => return Limits::default(),
        Err(error) => {
            log::warn!("could not read the usage limits: {error:#}");
            return Limits::default();
        }
    };
    match serde_json::from_str(&text) {
        Ok(UsageFile::Limits(limits)) => limits,
        Ok(UsageFile::Single(limit)) => {
            let mut limits = Limits::default();
            limits.merge(limit);
            limits
        }
        Err(error) => {
            log::warn!("{} is damaged: {error}", path.display());
            Limits::default()
        }
    }
}

pub fn save_limits(path: &Path, limits: &Limits) -> Result<()> {
    write_json(path, limits)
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

    fn limit_in(window: LimitWindow, percent: u8, resets_at: u64, reported_at: u64) -> RateLimit {
        RateLimit {
            window,
            status: LimitStatus::Allowed,
            percent: Some(percent),
            resets_at: Some(resets_at),
            reported_at,
        }
    }

    #[test]
    fn each_window_keeps_its_last_report_and_only_a_real_change_is_written() {
        let five_hour = |percent, resets_at, reported_at| {
            limit_in(LimitWindow::FiveHour, percent, resets_at, reported_at)
        };
        let rejected = RateLimit {
            status: LimitStatus::Rejected,
            ..five_hour(40, 100, 2)
        };
        let cases = [
            (None, five_hour(40, 100, 1), true),
            (Some(five_hour(40, 100, 1)), five_hour(40, 100, 2), false),
            (Some(five_hour(40, 100, 1)), five_hour(40, 100, 1), false),
            (Some(five_hour(40, 100, 1)), five_hour(41, 100, 2), true),
            (Some(five_hour(40, 100, 1)), five_hour(40, 200, 2), true),
            (Some(five_hour(40, 100, 1)), rejected, true),
        ];
        for (current, reported, write) in cases {
            let mut limits = Limits {
                five_hour: current,
                week: None,
            };

            assert_eq!(limits.merge(reported), write, "{current:?} -> {reported:?}");
            assert_eq!(
                limits,
                Limits {
                    five_hour: Some(reported),
                    week: None
                }
            );
        }
    }

    #[test]
    fn a_weekly_report_fills_the_week_and_keeps_the_five_hour_limit() {
        let five_hour = limit_in(LimitWindow::FiveHour, 40, 100, 1);
        let week = limit_in(LimitWindow::SevenDay, 12, 900, 2);
        let mut limits = Limits::default();

        assert!(limits.merge(five_hour));
        assert!(limits.merge(week));

        assert_eq!(
            limits,
            Limits {
                five_hour: Some(five_hour),
                week: Some(week)
            }
        );
    }

    #[test]
    fn model_weekly_and_unknown_reports_are_ignored() {
        let mut limits = Limits::default();

        for window in [
            LimitWindow::SevenDayOpus,
            LimitWindow::SevenDaySonnet,
            LimitWindow::Other,
        ] {
            assert!(!limits.merge(limit_in(window, 50, 100, 1)));
        }

        assert_eq!(limits, Limits::default());
    }

    #[test]
    fn the_status_bar_windows_are_five_hour_then_week() {
        let week = limit_in(LimitWindow::SevenDay, 12, 900, 2);
        let limits = Limits {
            five_hour: None,
            week: Some(week),
        };

        assert_eq!(
            limits.windows(),
            [
                (LimitWindow::FiveHour, None),
                (LimitWindow::SevenDay, Some(&week))
            ]
        );
        assert_eq!(LimitWindow::FiveHour.label(), "5h");
        assert_eq!(LimitWindow::SevenDay.label(), "week");
    }

    #[test]
    fn saved_limits_load_back_equal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        let limits = Limits {
            five_hour: Some(limit_in(LimitWindow::FiveHour, 40, 100, NOW)),
            week: Some(limit()),
        };

        save_limits(&path, &limits).unwrap();

        assert_eq!(load_limits(&path), limits);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn an_old_file_with_one_limit_loads_into_its_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        std::fs::write(&path, serde_json::to_string(&limit()).unwrap()).unwrap();

        assert_eq!(
            load_limits(&path),
            Limits {
                five_hour: None,
                week: Some(limit())
            }
        );
    }

    #[test]
    fn an_old_file_with_an_ignored_window_loads_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        let opus = limit_in(LimitWindow::SevenDayOpus, 50, 100, NOW);
        std::fs::write(&path, serde_json::to_string(&opus).unwrap()).unwrap();

        assert_eq!(load_limits(&path), Limits::default());
    }

    #[test]
    fn a_missing_or_broken_file_gives_no_limits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.json");
        assert_eq!(load_limits(&path), Limits::default());

        std::fs::write(&path, "{ not json").unwrap();

        assert_eq!(load_limits(&path), Limits::default());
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
