//! Running totals that outlive a restart: output tokens served, GPU energy
//! and, with a tariff, what it cost, over the last 24 hours, 7 days, 30 days
//! and since the totals began.
//!
//! The meter's counters only grow while the plugin runs, so each publish adds
//! what they gained since the previous one to the current hour. Hours older
//! than 30 days are folded into the all-time sum, so the file stays small,
//! and windows ending now need no time zone.
//!
//! The file is `powermetrics/totals.json` under `MESH_LLM_HOME`, or under
//! `~/.mesh-llm` like the payments plugin's ledger. A file that cannot be read
//! is set aside as `totals.json.unreadable`, never overwritten.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;
const HOUR: u64 = 3600;
/// Hours kept one by one; older ones only count in the all-time sum.
const KEPT_HOURS: u64 = 30 * 24;
/// Idle draw is only trusted once this much idle time is in a window.
const MIN_IDLE_SECONDS: f64 = 5.0;

/// What the meter has measured since the plugin started; only grows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Counters {
    pub output_tokens: u64,
    pub busy_joules: f64,
    pub busy_seconds: f64,
    pub idle_joules: f64,
    pub idle_seconds: f64,
}

/// The work of one stretch of time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Amounts {
    output_tokens: u64,
    busy_joules: f64,
    busy_seconds: f64,
    idle_joules: f64,
    idle_seconds: f64,
}

impl Amounts {
    fn add(&mut self, other: &Amounts) {
        self.output_tokens += other.output_tokens;
        self.busy_joules += other.busy_joules;
        self.busy_seconds += other.busy_seconds;
        self.idle_joules += other.idle_joules;
        self.idle_seconds += other.idle_seconds;
    }

    /// What `now` gained over `before`. A counter that went back means the
    /// meter started again, so `now` is all new.
    fn gained(before: &Counters, now: &Counters) -> Amounts {
        let restarted = now.output_tokens < before.output_tokens
            || now.busy_joules < before.busy_joules
            || now.busy_seconds < before.busy_seconds
            || now.idle_joules < before.idle_joules
            || now.idle_seconds < before.idle_seconds;
        let before = if restarted {
            Counters::default()
        } else {
            *before
        };
        Amounts {
            output_tokens: now.output_tokens - before.output_tokens,
            busy_joules: now.busy_joules - before.busy_joules,
            busy_seconds: now.busy_seconds - before.busy_seconds,
            idle_joules: now.idle_joules - before.idle_joules,
            idle_seconds: now.idle_seconds - before.idle_seconds,
        }
    }

    fn is_empty(&self) -> bool {
        *self == Amounts::default()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Hour {
    /// Unix seconds divided by 3600.
    hour: u64,
    #[serde(flatten)]
    amounts: Amounts,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Stored {
    version: u32,
    /// When the totals began, Unix seconds.
    since_unix: u64,
    /// Everything older than the hours kept below.
    older: Amounts,
    hours: Vec<Hour>,
}

impl Stored {
    fn new(now_unix: u64) -> Self {
        Self {
            version: VERSION,
            since_unix: now_unix,
            older: Amounts::default(),
            hours: Vec::new(),
        }
    }
}

pub struct Totals {
    path: Option<PathBuf>,
    stored: Stored,
    last: Counters,
    unsaved: bool,
}

/// One window's totals, as published.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WindowPayload {
    pub output_tokens: u64,
    /// GPU energy while the node served, idle draw included.
    pub serving_wh: f64,
    /// GPU energy over the whole window, serving and idle.
    pub energy_wh: f64,
    /// Serving energy on top of the idle draw, once enough idle time is in
    /// the window to know that draw.
    pub serving_above_idle_wh: Option<f64>,
    /// With a tariff: what `energy_wh` cost.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// With a tariff: what `serving_above_idle_wh` cost, the extra a running
    /// machine paid to serve.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_above_idle: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TotalsPayload {
    pub since_unix: u64,
    pub last_24h: WindowPayload,
    pub last_7d: WindowPayload,
    pub last_30d: WindowPayload,
    pub all_time: WindowPayload,
}

/// Where the totals live: `$MESH_LLM_HOME/powermetrics/totals.json`, or
/// `~/.mesh-llm/powermetrics/totals.json`.
pub fn default_path() -> Option<PathBuf> {
    let root = match std::env::var_os("MESH_LLM_HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home),
        _ => {
            let home = std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .or_else(|| std::env::var_os("USERPROFILE"))?;
            PathBuf::from(home).join(".mesh-llm")
        }
    };
    Some(root.join("powermetrics").join("totals.json"))
}

impl Totals {
    /// Reads the totals at `path`, or starts new ones. `None` keeps them in
    /// memory only.
    pub fn load(path: Option<PathBuf>, now_unix: u64) -> Self {
        let stored = path
            .as_deref()
            .and_then(|path| read(path, now_unix))
            .unwrap_or_else(|| Stored::new(now_unix));
        Self {
            path,
            stored,
            last: Counters::default(),
            unsaved: false,
        }
    }

    /// Adds what the meter gained since the previous call to the current hour.
    pub fn record(&mut self, counters: Counters, now_unix: u64) {
        let gained = Amounts::gained(&self.last, &counters);
        self.last = counters;
        if gained.is_empty() {
            return;
        }
        let hour = now_unix / HOUR;
        match self.stored.hours.last_mut() {
            Some(last) if last.hour == hour => last.amounts.add(&gained),
            _ => self.stored.hours.push(Hour {
                hour,
                amounts: gained,
            }),
        }
        let oldest_kept = hour.saturating_sub(KEPT_HOURS - 1);
        let older: Vec<Hour> = self
            .stored
            .hours
            .iter()
            .filter(|kept| kept.hour < oldest_kept)
            .cloned()
            .collect();
        for hour in &older {
            self.stored.older.add(&hour.amounts);
        }
        self.stored.hours.retain(|kept| kept.hour >= oldest_kept);
        self.unsaved = true;
    }

    /// Writes the totals if anything changed. Returns false when that failed.
    pub fn save(&mut self) -> bool {
        let Some(path) = self.path.as_deref() else {
            return true;
        };
        if !self.unsaved {
            return true;
        }
        let saved = write(path, &self.stored);
        if saved {
            self.unsaved = false;
        }
        saved
    }

    pub fn payload(&self, now_unix: u64, tariff: Option<&crate::price::Tariff>) -> TotalsPayload {
        let hour = now_unix / HOUR;
        let within = |hours: u64| {
            let mut sum = Amounts::default();
            for kept in &self.stored.hours {
                if kept.hour + hours > hour {
                    sum.add(&kept.amounts);
                }
            }
            window(&sum, tariff)
        };
        let mut all = self.stored.older;
        for kept in &self.stored.hours {
            all.add(&kept.amounts);
        }
        TotalsPayload {
            since_unix: self.stored.since_unix,
            last_24h: within(24),
            last_7d: within(7 * 24),
            last_30d: within(KEPT_HOURS),
            all_time: window(&all, tariff),
        }
    }
}

fn window(sum: &Amounts, tariff: Option<&crate::price::Tariff>) -> WindowPayload {
    let wh = |joules: f64| joules / 3600.0;
    let idle_watts =
        (sum.idle_seconds >= MIN_IDLE_SECONDS).then(|| sum.idle_joules / sum.idle_seconds);
    let serving_above_idle_wh =
        idle_watts.map(|idle| wh((sum.busy_joules - idle * sum.busy_seconds).max(0.0)));
    let energy_wh = wh(sum.busy_joules + sum.idle_joules);
    WindowPayload {
        output_tokens: sum.output_tokens,
        serving_wh: wh(sum.busy_joules),
        energy_wh,
        serving_above_idle_wh,
        cost: tariff.map(|tariff| tariff.cost_of_wh(energy_wh)),
        cost_above_idle: tariff
            .and_then(|tariff| serving_above_idle_wh.map(|wh| tariff.cost_of_wh(wh))),
    }
}

/// The stored totals, or `None` to start new ones. A file that exists but
/// cannot be used is moved aside first, so starting again never destroys it.
fn read(path: &Path, now_unix: u64) -> Option<Stored> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            eprintln!(
                "powermetrics-plugin: totals not read from {}: {error}",
                path.display()
            );
            set_aside(path);
            return None;
        }
    };
    match serde_json::from_str::<Stored>(&text) {
        Ok(stored) if stored.version == VERSION && stored.since_unix <= now_unix => Some(stored),
        Ok(_) | Err(_) => {
            eprintln!(
                "powermetrics-plugin: totals in {} not understood, starting new ones",
                path.display()
            );
            set_aside(path);
            None
        }
    }
}

fn set_aside(path: &Path) {
    let mut aside = path.as_os_str().to_owned();
    aside.push(".unreadable");
    let _ = std::fs::rename(path, PathBuf::from(aside));
}

/// Writes next to `path`, then renames over it, so a crash mid-write leaves
/// the previous totals whole.
fn write(path: &Path, stored: &Stored) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    let Ok(text) = serde_json::to_string(stored) else {
        return false;
    };
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::create_dir_all(dir).is_ok()
        && std::fs::write(&temporary, text).is_ok()
        && std::fs::rename(&temporary, path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_800_000_000;

    fn counters(tokens: u64, busy_j: f64, busy_s: f64, idle_j: f64, idle_s: f64) -> Counters {
        Counters {
            output_tokens: tokens,
            busy_joules: busy_j,
            busy_seconds: busy_s,
            idle_joules: idle_j,
            idle_seconds: idle_s,
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("powermetrics-totals-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("powermetrics").join("totals.json")
    }

    #[test]
    fn each_record_adds_only_what_the_meter_gained() {
        let mut totals = Totals::load(None, T0);
        totals.record(counters(100, 3600.0, 10.0, 360.0, 36.0), T0);
        totals.record(counters(250, 7200.0, 20.0, 720.0, 72.0), T0 + 60);
        let day = totals.payload(T0 + 60, None).last_24h;
        assert_eq!(day.output_tokens, 250);
        assert!((day.serving_wh - 2.0).abs() < 1e-9);
        assert!((day.energy_wh - 2.2).abs() < 1e-9);
        // 10 W idle over 20 s of serving is 200 J: 7000 J above idle.
        let above = day.serving_above_idle_wh.unwrap();
        assert!((above - 7000.0 / 3600.0).abs() < 1e-9, "{above}");
    }

    #[test]
    fn a_meter_that_started_again_counts_from_zero() {
        let mut totals = Totals::load(None, T0);
        totals.record(counters(500, 0.0, 0.0, 0.0, 0.0), T0);
        totals.record(counters(20, 0.0, 0.0, 0.0, 0.0), T0 + 10);
        assert_eq!(totals.payload(T0 + 10, None).all_time.output_tokens, 520);
    }

    #[test]
    fn windows_end_now_and_old_hours_fold_into_all_time() {
        let mut totals = Totals::load(None, T0);
        totals.record(counters(1, 0.0, 0.0, 0.0, 0.0), T0);
        totals.record(counters(11, 0.0, 0.0, 0.0, 0.0), T0 + 2 * 24 * HOUR);
        totals.record(counters(111, 0.0, 0.0, 0.0, 0.0), T0 + 40 * 24 * HOUR);
        let now = T0 + 40 * 24 * HOUR;
        let payload = totals.payload(now, None);
        assert_eq!(payload.last_24h.output_tokens, 100);
        assert_eq!(payload.last_7d.output_tokens, 100);
        assert_eq!(payload.last_30d.output_tokens, 100);
        assert_eq!(payload.all_time.output_tokens, 111);
        assert_eq!(totals.stored.hours.len(), 1);
        assert_eq!(totals.stored.older.output_tokens, 11);
        assert_eq!(payload.since_unix, T0);
    }

    #[test]
    fn idle_draw_needs_idle_time_in_the_window() {
        let mut totals = Totals::load(None, T0);
        totals.record(counters(10, 3600.0, 10.0, 0.0, 0.0), T0);
        let day = totals.payload(T0, None).last_24h;
        assert_eq!(day.serving_above_idle_wh, None);
        assert!((day.serving_wh - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_tariff_prices_the_energy() {
        let tariff = crate::price::Tariff::from_args(
            ["--electricity-price-per-kwh", "0.25"].map(String::from),
        )
        .unwrap()
        .unwrap();
        let mut totals = Totals::load(None, T0);
        // 2 kWh in all, 1 kWh of it serving on top of a 0 W idle draw.
        totals.record(counters(1, 3_600_000.0, 100.0, 3_600_000.0, 100.0), T0);
        let day = totals.payload(T0, Some(&tariff)).last_24h;
        assert!((day.cost.unwrap() - 0.5).abs() < 1e-9);
        // Idle draw 36 kW over 100 s of serving eats the whole busy energy.
        assert_eq!(day.cost_above_idle, Some(0.0));
        let unpriced = totals.payload(T0, None).last_24h;
        assert_eq!((unpriced.cost, unpriced.cost_above_idle), (None, None));
    }

    #[test]
    fn totals_survive_a_restart_through_the_file() {
        let path = scratch("restart");
        let mut first = Totals::load(Some(path.clone()), T0);
        first.record(counters(42, 36.0, 1.0, 0.0, 0.0), T0);
        assert!(first.save());
        let mut second = Totals::load(Some(path.clone()), T0 + 100);
        second.record(counters(8, 0.0, 0.0, 0.0, 0.0), T0 + 100);
        let payload = second.payload(T0 + 100, None);
        assert_eq!(payload.all_time.output_tokens, 50);
        assert_eq!(payload.since_unix, T0);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn an_unreadable_file_is_set_aside_not_overwritten() {
        let path = scratch("broken");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        let mut totals = Totals::load(Some(path.clone()), T0);
        let mut aside = path.as_os_str().to_owned();
        aside.push(".unreadable");
        assert_eq!(
            std::fs::read_to_string(PathBuf::from(aside)).unwrap(),
            "not json"
        );
        totals.record(counters(1, 0.0, 0.0, 0.0, 0.0), T0);
        assert!(totals.save());
        assert_eq!(
            Totals::load(Some(path.clone()), T0)
                .payload(T0, None)
                .all_time
                .output_tokens,
            1
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn nothing_new_writes_nothing() {
        let path = scratch("quiet");
        let mut totals = Totals::load(Some(path.clone()), T0);
        totals.record(Counters::default(), T0);
        assert!(totals.save());
        assert!(!path.exists());
    }
}
