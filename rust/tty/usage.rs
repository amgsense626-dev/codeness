//! `/usage` state, request and view model for the Settings `Usage` tab.
//!
//! Legacy mounts `Settings defaultTab="Usage"` and its `Usage` child fetches
//! `GET /api/oauth/usage`. The fetch is off the terminal's keyboard thread: a
//! generation-tagged result lets Esc or a tab change invalidate it, and `r`
//! starts a new request only after an error. Rendering is shared with Status
//! and Config; this module owns only the Usage states and progress bars.

use serde_json::Value;
use std::sync::mpsc::{self, Receiver};
use std::thread;

#[derive(Clone, Debug, PartialEq)]
pub struct RateLimit {
    pub utilization: Option<f64>,
    pub resets_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Utilization {
    pub five_hour: Option<RateLimit>,
    pub seven_day: Option<RateLimit>,
    pub seven_day_sonnet: Option<RateLimit>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LoadState {
    Loading,
    Error(String),
    Loaded(Utilization),
}

#[derive(Debug)]
pub struct UsageState {
    state: LoadState,
    subscription_type: Option<String>,
    generation: u64,
    pending: Option<Receiver<(u64, Result<Option<Value>, String>)>>,
}

impl UsageState {
    pub fn with_subscription(subscription_type: Option<String>) -> Self {
        Self {
            state: LoadState::Loading,
            subscription_type,
            generation: 0,
            pending: None,
        }
    }

    











     

    pub fn load_state(&self) -> &LoadState {
        &self.state
    }

    pub fn loading(&self) -> bool {
        matches!(self.state, LoadState::Loading)
    }

    pub fn can_retry(&self) -> bool {
        matches!(self.state, LoadState::Error(_))
    }

    /// Drop a result from a closed tab or an obsolete retry.
    pub fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending = None;
    }

    fn begin(&mut self) {
        self.state = LoadState::Loading;
        self.generation = self.generation.wrapping_add(1);
        self.pending = None;
    }

    pub fn request_retry(&mut self) -> bool {
        if !self.can_retry() {
            return false;
        }
        self.begin();
        true
    }

    pub fn fetch(&mut self) {
        if !self.loading() || self.pending.is_some() {
            return;
        }
        let generation = self.generation;
        let (sender, receiver) = mpsc::channel();
        self.pending = Some(receiver);
        thread::spawn(move || {
            let result = fetch_utilization();
            // Closing Settings while the request is running is not an error.
            let _ = sender.send((generation, result));
        });
    }

    /// Poll without ever blocking crossterm's input loop.
    pub fn poll(&mut self) -> bool {
        let Some(receiver) = &self.pending else {
            return false;
        };
        let Ok((generation, result)) = receiver.try_recv() else {
            return false;
        };
        self.pending = None;
        if generation != self.generation {
            return false;
        }
        self.state = match result {
            Ok(Some(value)) => LoadState::Loaded(parse_utilization(&value)),
            Ok(None) => LoadState::Loaded(Utilization::default()),
            Err(error) => LoadState::Error(error),
        };
        true
    }

    fn visible_limits<'a>(
        &self,
        utilization: &'a Utilization,
    ) -> Vec<(&'static str, &'a RateLimit)> {
        let mut limits = Vec::new();
        if let Some(limit) = &utilization.five_hour {
            limits.push(("Current session", limit));
        }
        if let Some(limit) = &utilization.seven_day {
            limits.push(("Current week (all models)", limit));
        }
        // `Usage.tsx:151`: Max, Team and an unknown plan have a Sonnet bar.
        if matches!(
            self.subscription_type.as_deref(),
            Some("max" | "team") | None
        ) && let Some(limit) = &utilization.seven_day_sonnet
        {
            limits.push(("Current week (Sonnet only)", limit));
        }
        limits
            .into_iter()
            .filter(|(_, limit)| limit.utilization.is_some())
            .collect()
    }

    pub fn lines(
        &self,
        max_width: usize,
        cancel_shortcut: &str,
        retry_shortcut: &str,
    ) -> Vec<String> {
        match &self.state {
            LoadState::Loading => vec![
                "Loading usage data…".to_owned(),
                format!("{cancel_shortcut} to cancel"),
            ],
            LoadState::Error(error) => vec![
                format!("Error: {error}"),
                format!("{retry_shortcut} to retry · {cancel_shortcut} to cancel"),
            ],
            LoadState::Loaded(utilization) => {
                let limits = self.visible_limits(utilization);
                let mut lines = Vec::new();
                if limits.is_empty() {
                    lines.push("/usage is only available for subscription plans.".to_owned());
                }
                for (title, limit) in limits {
                    let utilization = limit.utilization.unwrap_or(0.0);
                    let used = format!("{}% used", utilization.floor() as u64);
                    let reset = limit.resets_at.as_deref().and_then(format_reset_text);
                    if max_width >= 62 {
                        lines.push(title.to_owned());
                        lines.push(format!("{} {used}", progress_bar(utilization / 100.0, 50)));
                        if let Some(reset) = reset {
                            lines.push(format!("Resets {reset}"));
                        }
                    } else {
                        lines.push(match &reset {
                            Some(reset) => format!("{title} · Resets {reset}"),
                            None => title.to_owned(),
                        });
                        lines.push(progress_bar(utilization / 100.0, max_width));
                        lines.push(used);
                    }
                    lines.push(String::new());
                }
                lines.push(format!("{cancel_shortcut} to cancel"));
                lines
            }
        }
    }
}

/// `services/api/usage.ts:23-57`, using the existing auth and transport seams.
/// No network request is made when legacy would return `{}` or `null` locally.
pub fn fetch_utilization() -> Result<Option<Value>, String> {
    let config_dir = crate::auth::config_dir().map_err(|error| error.to_string())?;
    let Some((access_token, scopes)) = crate::auth::settings_sync_oauth_tokens(&config_dir) else {
        return Ok(None);
    };
    let subscriber = crate::auth::stored_subscriber_flags(&config_dir).0;
    if !subscriber || !scopes.iter().any(|scope| scope == "user:profile") {
        return Ok(Some(Value::Object(Default::default())));
    }
    // Legacy deliberately skips expired credentials rather than issuing a 401.
    // `inspect` has already done that validity classification for the TUI.
    if !crate::auth::inspect()
        .map_err(|error| error.to_string())?
        .oauth_supported
    {
        return Ok(None);
    }
    let base_api_url = crate::auth::configured_api_base_url().map_err(|error| error.to_string())?;
    crate::api::UtilizationClient {
        transport: &crate::api::ReqwestUtilizationTransport,
        base_api_url: &base_api_url,
        access_token: &access_token,
    }
    .fetch()
    .map(Some)
}

fn parse_utilization(value: &Value) -> Utilization {
    fn limit(value: Option<&Value>) -> Option<RateLimit> {
        let value = value.filter(|value| !value.is_null())?;
        Some(RateLimit {
            utilization: value.get("utilization").and_then(Value::as_f64),
            resets_at: value
                .get("resets_at")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
    Utilization {
        five_hour: limit(value.get("five_hour")),
        seven_day: limit(value.get("seven_day")),
        seven_day_sonnet: limit(value.get("seven_day_sonnet")),
    }
}

/// The nine glyph cells in `design-system/ProgressBar.tsx`.
fn progress_bar(ratio: f64, width: usize) -> String {
    const BLOCKS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
    let ratio = ratio.clamp(0.0, 1.0);
    let whole = (ratio * width as f64).floor() as usize;
    let mut result: String = std::iter::repeat_n('█', whole).collect();
    if whole < width {
        let remainder = ratio * width as f64 - whole as f64;
        let middle = (remainder * BLOCKS.len() as f64).floor() as usize;
        result.push(BLOCKS[middle]);
        result.extend(std::iter::repeat_n(' ', width - whole - 1));
    }
    result
}

fn format_reset_text(resets_at: &str) -> Option<String> {
    use chrono::{DateTime, Datelike, Local, Timelike};
    let date = DateTime::parse_from_rfc3339(resets_at)
        .ok()?
        .with_timezone(&Local);
    let now = Local::now();
    let hours = (date - now).num_milliseconds() as f64 / 3_600_000.0;
    let minute = if date.minute() == 0 {
        String::new()
    } else {
        format!(":{:02}", date.minute())
    };
    let hour = match date.hour() % 12 {
        0 => 12,
        hour => hour,
    };
    let suffix = if date.hour() < 12 { "am" } else { "pm" };
    let timezone = date.format("%Z");
    let time = if hours > 24.0 {
        let year = (date.year() != now.year())
            .then(|| format!(", {}", date.year()))
            .unwrap_or_default();
        format!(
            "{} {}{year}, {hour}{minute} {suffix}",
            date.format("%b"),
            date.day()
        )
    } else {
        format!("{hour}{minute} {suffix}")
    };
    // V8 scope: the error frame and bars are pinned; timezone spelling follows
    // the host's chrono implementation rather than an Intl lookup.
    Some(format!("{time} ({timezone})"))
}












































































 
