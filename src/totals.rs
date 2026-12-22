//! Running totals that outlive a restart: output tokens served, GPU energy
//! and, with a tariff, what it cost, over the last 24 hours, 7 days, 30 days
//! and since the totals began.
//!
//! The meter's counters only grow while the plugin runs, so each publish adds
//! what they gained since the previous one to the current hour. Hours older
//! than 30 days are folded into the all-time sum, so the file stays small,
//! and windows ending now need no time zone.
//!
//! The sensor reads the whole GPU, so a game played on the machine is in it.
//! While the node has nothing to do it only costs the resting draw, so what a
//! quiet hour drew above that went to other programs, and is counted apart.
//! The resting draw is the lowest hourly mean within a day, or within a week
//! when that day never saw the GPU at rest. Being worked out from the kept
//! hours, it also sorts out a game that was already running when the totals
//! began, once a quiet hour follows.
//!
//! The file is `powermetrics/totals.json` under `MESH_LLM_HOME`, or under
//! `~/.mesh-llm` like the payments plugin's ledger. A file that makes no sense
//! is set aside as `totals.json.unreadable`, never overwritten. One process at
//! a time writes it: a second node on the machine counts in memory, and adds
//! what it served once the first has ended.

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

const VERSION: u32 = 1;
const HOUR: u64 = 3600;
/// Hours kept one by one; older ones only count in the all-time sum.
const KEPT_HOURS: u64 = 30 * 24;
/// An hour's idle draw is only trusted once this much idle time is in it.
const MIN_IDLE_SECONDS: f64 = 60.0;
/// The resting draw of an hour is looked for this many hours around it.
const RESTING_WITHIN_HOURS: u64 = 24;
/// A day may hold nothing but a game, which would then pass for rest: this many
/// hours around it say so. No more, since a GPU added to the machine raises the
/// resting draw for good.
const RESTING_KNOWN_WITHIN_HOURS: u64 = 7 * 24;
/// An idle GPU's draw drifts by itself (an RTX 4070 Ti went from 6.5 to 9.2 W
/// over one night). Only an hour further above the resting draw than this, or
/// than half of it on a big machine, was used by another program.
const IDLE_DRIFT_WATTS: f64 = 10.0;

/// The watts other programs draw when the GPU draws `quiet` with nothing for
/// the node to do, and `resting` when nothing uses it at all.
pub fn others_watts(quiet: f64, resting: f64) -> f64 {
    let above = quiet - resting;
    if above > IDLE_DRIFT_WATTS.max(resting / 2.0) {
        above
    } else {
        0.0
    }
}

/// What the meter has measured since the plugin started; only grows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Counters {
    pub output_tokens: u64,
    pub busy_joules: f64,
    pub busy_seconds: f64,
    pub idle_joules: f64,
    pub idle_seconds: f64,
    /// The part of the idle figures right after work, clocks still up.
    pub settling_joules: f64,
    pub settling_seconds: f64,
}

/// The work of one stretch of time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Amounts {
    output_tokens: u64,
    busy_joules: f64,
    busy_seconds: f64,
    idle_joules: f64,
    idle_seconds: f64,
    /// Part of the idle figures. Files from 0.3.0 don't have it.
    #[serde(default)]
    settling_joules: f64,
    #[serde(default)]
    settling_seconds: f64,
}

/// Where one stretch's energy went, apart from the node's own idle draw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Split {
    /// Drawn by other programs while the node had nothing to do.
    others_idle_joules: f64,
    /// Drawn by other programs while the node served: what they drew in the
    /// rest of the hour, taken to go on.
    others_busy_joules: f64,
    /// What serving added on top of everything the GPU drew anyway.
    above_idle_joules: f64,
}

impl Split {
    fn add(&mut self, other: &Split) {
        self.others_idle_joules += other.others_idle_joules;
        self.others_busy_joules += other.others_busy_joules;
        self.above_idle_joules += other.above_idle_joules;
    }
}

impl Amounts {
    fn add(&mut self, other: &Amounts) {
        self.output_tokens += other.output_tokens;
        self.busy_joules += other.busy_joules;
        self.busy_seconds += other.busy_seconds;
        self.idle_joules += other.idle_joules;
        self.idle_seconds += other.idle_seconds;
        self.settling_joules += other.settling_joules;
        self.settling_seconds += other.settling_seconds;
    }

    /// Mean draw while the node had nothing to do and the GPU had settled.
    fn quiet_watts(&self) -> Option<f64> {
        let seconds = self.idle_seconds - self.settling_seconds;
        (seconds >= MIN_IDLE_SECONDS)
            .then(|| (self.idle_joules - self.settling_joules).max(0.0) / seconds)
    }

    /// Splits this stretch's energy, given what the GPU draws at rest. Without
    /// enough idle time of its own, it is taken to have been at rest.
    fn split(&self, resting: f64) -> Split {
        let quiet = self.quiet_watts().unwrap_or(resting);
        let others = others_watts(quiet, resting);
        // Never more than was measured above the resting draw.
        let drawn_by_others = |joules: f64, seconds: f64| {
            (others * seconds).min((joules - resting * seconds).max(0.0))
        };
        Split {
            others_idle_joules: drawn_by_others(
                self.idle_joules - self.settling_joules,
                self.idle_seconds - self.settling_seconds,
            ) + drawn_by_others(self.settling_joules, self.settling_seconds),
            others_busy_joules: drawn_by_others(self.busy_joules, self.busy_seconds),
            above_idle_joules: (self.busy_joules - quiet * self.busy_seconds).max(0.0),
        }
    }

    /// What `now` gained over `before`. A counter that went back means the
    /// meter started again, so `now` is all new.
    fn gained(before: &Counters, now: &Counters) -> Amounts {
        let restarted = now.output_tokens < before.output_tokens
            || now.busy_joules < before.busy_joules
            || now.busy_seconds < before.busy_seconds
            || now.idle_joules < before.idle_joules
            || now.idle_seconds < before.idle_seconds
            || now.settling_joules < before.settling_joules
            || now.settling_seconds < before.settling_seconds;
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
            settling_joules: now.settling_joules - before.settling_joules,
            settling_seconds: now.settling_seconds - before.settling_seconds,
        }
    }

    fn is_empty(&self) -> bool {
        *self == Amounts::default()
    }

    fn busy_only(&self) -> Self {
        Self {
            output_tokens: self.output_tokens,
            busy_joules: self.busy_joules,
            busy_seconds: self.busy_seconds,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Hour {
    /// Unix seconds divided by 3600.
    hour: u64,
    #[serde(flatten)]
    amounts: Amounts,
    /// Where its energy went, kept once no later hour can change it: by the
    /// time it is folded, the quiet hours before it are gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    split: Option<Split>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Stored {
    version: u32,
    /// When the totals began, Unix seconds.
    since_unix: u64,
    /// Everything older than the hours kept below.
    older: Amounts,
    /// Where the energy in `older` went, worked out as each hour was folded.
    #[serde(default)]
    older_split: Split,
    hours: Vec<Hour>,
}

impl Stored {
    fn new(now_unix: u64) -> Self {
        Self {
            version: VERSION,
            since_unix: now_unix,
            older: Amounts::default(),
            older_split: Split::default(),
            hours: Vec::new(),
        }
    }

    /// What the GPU draws at rest around `hour`: the lowest quiet draw within
    /// a day of it, unless the week around shows that day was never at rest, or
    /// of all kept hours when none that close had any.
    fn resting_watts(&self, hour: u64) -> Option<f64> {
        let lowest = |within: u64| {
            self.hours
                .iter()
                .filter(|kept| kept.hour.abs_diff(hour) <= within)
                .filter_map(|kept| kept.amounts.quiet_watts())
                .min_by(f64::total_cmp)
        };
        let week = lowest(RESTING_KNOWN_WITHIN_HOURS).or_else(|| lowest(u64::MAX))?;
        lowest(RESTING_WITHIN_HOURS)
            .filter(|day| others_watts(*day, week) == 0.0)
            .or(Some(week))
    }

    fn split(&self, hour: &Hour) -> Option<Split> {
        hour.split
            .or_else(|| Some(hour.amounts.split(self.resting_watts(hour.hour)?)))
    }

    /// Keeps the split of the hours whose whole surroundings are measured.
    fn keep_splits(&mut self, now_hour: u64) {
        let last = now_hour.saturating_sub(RESTING_KNOWN_WITHIN_HOURS);
        let splits: Vec<Option<Split>> = self.hours.iter().map(|kept| self.split(kept)).collect();
        for (kept, split) in self.hours.iter_mut().zip(splits) {
            if kept.hour < last {
                kept.split = split;
            }
        }
    }
}

pub struct Totals {
    path: Option<PathBuf>,
    stored: Stored,
    last: Counters,
    unsaved: bool,
    /// What the file held is in `stored`, and this process may write it.
    opened: bool,
    /// Keeps other processes from writing the file as long as this one lives.
    _lock: Option<File>,
}

/// One window's totals, as published.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WindowPayload {
    pub output_tokens: u64,
    /// The node's GPU energy while it served, idle draw included.
    pub serving_wh: f64,
    /// The node's GPU energy over the whole window, serving and idle.
    pub energy_wh: f64,
    /// GPU energy other programs drew meanwhile (a game, the desktop), which
    /// is in none of the other figures.
    pub other_programs_wh: f64,
    /// Serving energy on top of the idle draw, once enough idle time has been
    /// measured to know that draw.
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
        let mut totals = Self {
            path,
            stored: Stored::new(now_unix),
            last: Counters::default(),
            unsaved: false,
            opened: false,
            _lock: None,
        };
        if let Err(error) = totals.open() {
            eprintln!("powermetrics-plugin: totals kept in memory for now: {error:#}");
        }
        totals
    }

    /// Takes the file over, adding what was counted before it could be.
    fn open(&mut self) -> anyhow::Result<()> {
        if let Some(path) = self.path.as_deref() {
            let lock = lock(path)?;
            if let Some(mut stored) = read(path)? {
                // Whoever held the file counted the idle time meanwhile.
                stored.older.add(&self.stored.older.busy_only());
                stored.older_split.add(&Split {
                    others_idle_joules: 0.0,
                    ..self.stored.older_split
                });
                stored
                    .hours
                    .extend(self.stored.hours.iter().map(|kept| Hour {
                        hour: kept.hour,
                        amounts: kept.amounts.busy_only(),
                        split: None,
                    }));
                self.stored = stored;
            }
            self._lock = lock;
        }
        self.opened = true;
        Ok(())
    }

    /// Adds what the meter gained since the previous call to the current hour.
    pub fn record(&mut self, counters: Counters, now_unix: u64) {
        if !self.opened {
            // Said once, when loading: this is tried again at every call.
            let _ = self.open();
        }
        let gained = Amounts::gained(&self.last, &counters);
        self.last = counters;
        if gained.is_empty() {
            return;
        }
        let hour = now_unix / HOUR;
        match self.stored.hours.last_mut() {
            Some(last) if last.hour == hour => last.amounts.add(&gained),
            _ => {
                self.stored.hours.push(Hour {
                    hour,
                    amounts: gained,
                    split: None,
                });
                self.stored.keep_splits(hour);
            }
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
            if let Some(split) = self.stored.split(hour) {
                self.stored.older_split.add(&split);
            }
        }
        self.stored.hours.retain(|kept| kept.hour >= oldest_kept);
        self.unsaved = true;
    }

    /// Writes the totals if anything changed. Returns false when that failed.
    pub fn save(&mut self) -> bool {
        let Some(path) = self.path.as_deref() else {
            return true;
        };
        if !self.unsaved || !self.opened {
            return true;
        }
        let saved = write(path, &self.stored);
        if saved {
            self.unsaved = false;
        }
        saved
    }

    /// What the GPU draws now when nothing uses it, once a quiet minute has
    /// been measured.
    pub fn resting_watts(&self, now_unix: u64) -> Option<f64> {
        self.stored.resting_watts(now_unix / HOUR)
    }

    pub fn payload(&self, now_unix: u64, tariff: Option<&crate::price::Tariff>) -> TotalsPayload {
        let hour = now_unix / HOUR;
        let splits: Vec<(&Hour, Option<Split>)> = self
            .stored
            .hours
            .iter()
            .map(|kept| (kept, self.stored.split(kept)))
            .collect();
        // Adds the hours from `first` on to what `sum` and `split` start with.
        let since = |first: u64, mut sum: Amounts, mut split: Split| {
            let mut known = false;
            for (kept, kept_split) in splits.iter().filter(|(kept, _)| kept.hour >= first) {
                sum.add(&kept.amounts);
                if let Some(kept_split) = kept_split {
                    split.add(kept_split);
                    known = true;
                }
            }
            window(&sum, &split, known, tariff)
        };
        let within = |hours: u64| {
            let first = (hour + 1).saturating_sub(hours);
            since(first, Amounts::default(), Split::default())
        };
        TotalsPayload {
            since_unix: self.stored.since_unix,
            last_24h: within(24),
            last_7d: within(7 * 24),
            last_30d: within(KEPT_HOURS),
            all_time: since(0, self.stored.older, self.stored.older_split),
        }
    }
}

/// `known` says whether the resting draw was, so that `split` means something.
fn window(
    sum: &Amounts,
    split: &Split,
    known: bool,
    tariff: Option<&crate::price::Tariff>,
) -> WindowPayload {
    let wh = |joules: f64| joules / 3600.0;
    let serving_above_idle_wh = known.then(|| wh(split.above_idle_joules));
    let others = split.others_idle_joules + split.others_busy_joules;
    let energy_wh = wh(sum.busy_joules + sum.idle_joules - others);
    WindowPayload {
        output_tokens: sum.output_tokens,
        serving_wh: wh(sum.busy_joules - split.others_busy_joules),
        energy_wh,
        other_programs_wh: wh(others),
        serving_above_idle_wh,
        cost: tariff.map(|tariff| tariff.cost_of_wh(energy_wh)),
        cost_above_idle: tariff
            .and_then(|tariff| serving_above_idle_wh.map(|wh| tariff.cost_of_wh(wh))),
    }
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Fails while another process holds the file. `None` where files can't be
/// locked: writing it anyway is all that is left.
fn lock(path: &Path) -> anyhow::Result<Option<File>> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(file) = File::create(beside(path, ".lock")) else {
        return Ok(None);
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => bail!("another node writes {}", path.display()),
        Err(TryLockError::Error(_)) => Ok(None),
    }
}

/// The stored totals, or `None` to start new ones. A file whose content makes
/// no sense is moved aside first, so starting again never destroys it. One that
/// can't be read or moved right now is an error: it may be whole.
fn read(path: &Path) -> anyhow::Result<Option<Stored>> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    match serde_json::from_slice::<Stored>(&text) {
        Ok(stored) if stored.version == VERSION => Ok(Some(stored)),
        Ok(_) | Err(_) => {
            set_aside(path).with_context(|| format!("set aside {}", path.display()))?;
            eprintln!(
                "powermetrics-plugin: totals in {} not understood, starting new ones",
                path.display()
            );
            Ok(None)
        }
    }
}

/// Moves the file next to itself, under a name no earlier one has.
fn set_aside(path: &Path) -> std::io::Result<()> {
    let mut aside = beside(path, ".unreadable");
    let mut number = 1;
    while aside.exists() {
        number += 1;
        aside = beside(path, &format!(".unreadable.{number}"));
    }
    std::fs::rename(path, aside)
}

/// Writes next to `path`, then renames over it, so a crash mid-write leaves
/// the previous totals whole. The new ones reach the disk before the rename
/// does: a power cut would otherwise leave an empty file under the name.
fn write(path: &Path, stored: &Stored) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    let Ok(text) = serde_json::to_string(stored) else {
        return false;
    };
    let temporary = beside(path, ".tmp");
    let write_whole = || {
        let mut file = File::create(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    };
    std::fs::create_dir_all(dir).is_ok()
        && write_whole().is_ok()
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
            ..Counters::default()
        }
    }

    /// Totals from one counter gain per hour, starting at `T0`.
    fn hourly(gains: &[Counters]) -> (Totals, u64) {
        let mut totals = Totals::load(None, T0);
        let mut now = T0;
        for (hour, gain) in gains.iter().enumerate() {
            now = T0 + hour as u64 * HOUR;
            // As after a restart: each gain is counted whole.
            totals.last = Counters::default();
            totals.record(*gain, now);
        }
        (totals, now)
    }

    fn close(value: f64, expected: f64) {
        assert!((value - expected).abs() < 1e-6, "{value}, not {expected}");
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
    fn a_game_is_not_the_nodes_energy() {
        // An hour at rest at 10 W, one of a 210 W game, one at rest again.
        let rest = counters(0, 0.0, 0.0, 36_000.0, 3600.0);
        let game = counters(0, 0.0, 0.0, 756_000.0, 3600.0);
        let (totals, now) = hourly(&[rest, game, rest]);
        let tariff = crate::price::Tariff::from_args(
            ["--electricity-price-per-kwh", "0.25"].map(String::from),
        )
        .unwrap();
        let day = totals.payload(now, tariff.as_ref()).last_24h;
        close(day.energy_wh, 30.0);
        close(day.other_programs_wh, 200.0);
        close(day.cost.unwrap(), 0.0075);
        assert_eq!(totals.resting_watts(now), Some(10.0));
    }

    #[test]
    fn a_game_already_on_at_the_start_is_sorted_out_by_a_later_quiet_hour() {
        let game = counters(0, 0.0, 0.0, 756_000.0, 3600.0);
        let (totals, now) = hourly(&[game]);
        // Nothing says yet that this GPU rests lower than 210 W.
        close(totals.payload(now, None).last_24h.energy_wh, 210.0);
        let rest = counters(0, 0.0, 0.0, 36_000.0, 3600.0);
        let (totals, now) = hourly(&[game, rest]);
        let day = totals.payload(now, None).last_24h;
        close(day.energy_wh, 20.0);
        close(day.other_programs_wh, 200.0);
    }

    /// One gain, counted whole, `hours` after `T0`.
    fn add(totals: &mut Totals, gain: Counters, hours: u64) {
        totals.last = Counters::default();
        totals.record(gain, T0 + hours * HOUR);
    }

    #[test]
    fn a_day_of_nothing_but_a_game_does_not_pass_for_rest() {
        let mut totals = Totals::load(None, T0);
        add(&mut totals, counters(0, 0.0, 0.0, 36_000.0, 3600.0), 0);
        // Off for three days, then straight into a 210 W game.
        add(&mut totals, counters(0, 0.0, 0.0, 756_000.0, 3600.0), 72);
        let now = T0 + 72 * HOUR;
        assert_eq!(totals.resting_watts(now), Some(10.0));
        let day = totals.payload(now, None).last_24h;
        close(day.energy_wh, 10.0);
        close(day.other_programs_wh, 200.0);
    }

    #[test]
    fn a_gpu_that_rests_higher_for_good_is_believed_after_a_week() {
        let mut totals = Totals::load(None, T0);
        add(&mut totals, counters(0, 0.0, 0.0, 36_000.0, 3600.0), 0);
        // A second GPU: the machine now rests at 60 W.
        for hour in 1..=169 {
            add(&mut totals, counters(0, 0.0, 0.0, 216_000.0, 3600.0), hour);
        }
        assert_eq!(totals.resting_watts(T0 + 168 * HOUR), Some(10.0));
        assert_eq!(totals.resting_watts(T0 + 169 * HOUR), Some(60.0));
    }

    #[test]
    fn hours_folded_one_by_one_keep_their_split() {
        let rest = counters(0, 0.0, 0.0, 36_000.0, 3600.0);
        let game = counters(0, 0.0, 0.0, 756_000.0, 3600.0);
        let mut totals = Totals::load(None, T0);
        // A quiet hour, three of a game, then nothing until ten days later.
        add(&mut totals, rest, 0);
        for hour in 1..=3 {
            add(&mut totals, game, hour);
        }
        for hour in 0..5 {
            add(&mut totals, rest, 240 + hour);
        }
        let all = totals.payload(T0 + 244 * HOUR, None).all_time;
        close(all.energy_wh, 90.0);
        close(all.other_programs_wh, 600.0);
        // Thirty days on, the quiet hour is folded first, then the game's.
        for hour in 0..5 {
            add(&mut totals, rest, KEPT_HOURS + hour);
        }
        assert_eq!(totals.stored.hours[0].hour, T0 / HOUR + 240);
        let all = totals.payload(T0 + (KEPT_HOURS + 4) * HOUR, None).all_time;
        close(all.energy_wh, 140.0);
        close(all.other_programs_wh, 600.0);
        let text = serde_json::to_string(&totals.stored).unwrap();
        assert_eq!(
            serde_json::from_str::<Stored>(&text).unwrap(),
            totals.stored
        );
    }

    #[test]
    fn a_file_from_0_3_1_keeps_its_figures() {
        let path = scratch("v031");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let hour = T0 / HOUR;
        let zero = r#""output_tokens":0,"busy_joules":0.0,"busy_seconds":0.0"#;
        let settling = r#""settling_joules":0.0,"settling_seconds":0.0"#;
        let text = format!(
            r#"{{"version":1,"since_unix":{T0},"older":{{{zero},"idle_joules":763200.0,"idle_seconds":3600.0,{settling}}},"older_split":{{"others_idle_joules":727200.0,"others_busy_joules":0.0,"above_idle_joules":0.0}},"hours":[{{"hour":{hour},{zero},"idle_joules":36000.0,"idle_seconds":3600.0,{settling}}},{{"hour":{},{zero},"idle_joules":3906000.0,"idle_seconds":3600.0,{settling}}}]}}"#,
            hour + 1
        );
        std::fs::write(&path, text).unwrap();
        let now = T0 + HOUR;
        let payload = Totals::load(Some(path.clone()), now).payload(now, None);
        close(payload.last_24h.other_programs_wh, 1075.0);
        close(payload.all_time.other_programs_wh, 1277.0);
        close(payload.all_time.energy_wh, 30.0);
        assert!(path.exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn serving_during_a_game_only_costs_what_it_added() {
        let rest = counters(0, 0.0, 0.0, 36_000.0, 3600.0);
        // 100 s of serving at 260 W in an hour of a 210 W game.
        let both = counters(1000, 26_000.0, 100.0, 735_000.0, 3500.0);
        let (totals, now) = hourly(&[rest, both]);
        let day = totals.payload(now, None).last_24h;
        // 50 W on top of the game, over the resting 10 W for 100 s.
        close(day.serving_above_idle_wh.unwrap(), 5_000.0 / 3600.0);
        close(day.serving_wh, 6_000.0 / 3600.0);
        close(day.other_programs_wh, 200.0);
        close(day.energy_wh, 10.0 + 10.0 + 5_000.0 / 3600.0);
    }

    #[test]
    fn the_drift_of_an_idle_gpu_stays_the_nodes() {
        // One night on an RTX 4070 Ti: 6.5 W, then 9.2 W, nobody using it.
        let (totals, now) = hourly(&[
            counters(0, 0.0, 0.0, 23_400.0, 3600.0),
            counters(0, 0.0, 0.0, 33_120.0, 3600.0),
        ]);
        let day = totals.payload(now, None).last_24h;
        close(day.other_programs_wh, 0.0);
        close(day.energy_wh, 15.7);
        // A server resting at 400 W drifts by more watts than a desktop GPU.
        assert_eq!(others_watts(550.0, 400.0), 0.0);
        assert_eq!(others_watts(700.0, 400.0), 300.0);
    }

    #[test]
    fn the_clocks_staying_up_after_work_are_not_another_program() {
        let rest = counters(0, 0.0, 0.0, 36_000.0, 3600.0);
        // Requests all hour long: every idle second is right after one.
        let busy = Counters {
            settling_joules: 90_000.0,
            settling_seconds: 1800.0,
            ..counters(50_000, 270_000.0, 1800.0, 90_000.0, 1800.0)
        };
        let (totals, now) = hourly(&[rest, busy]);
        let day = totals.payload(now, None).last_24h;
        close(day.other_programs_wh, 0.0);
        close(day.energy_wh, 110.0);
        close(day.serving_above_idle_wh.unwrap(), 70.0);
    }

    #[test]
    fn folded_hours_keep_their_split() {
        let rest = counters(0, 0.0, 0.0, 36_000.0, 3600.0);
        let game = counters(0, 0.0, 0.0, 756_000.0, 3600.0);
        let (mut totals, _) = hourly(&[rest, game]);
        let now = T0 + 40 * 24 * HOUR;
        totals.last = Counters::default();
        totals.record(rest, now);
        assert_eq!(totals.stored.hours.len(), 1);
        let payload = totals.payload(now, None);
        close(payload.all_time.other_programs_wh, 200.0);
        close(payload.all_time.energy_wh, 30.0);
        close(payload.last_30d.other_programs_wh, 0.0);
    }

    #[test]
    fn a_file_from_0_3_0_is_read_and_its_games_sorted_out() {
        let path = scratch("v030");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let hour = T0 / HOUR;
        let zero = r#""output_tokens":0,"busy_joules":0.0,"busy_seconds":0.0"#;
        let text = format!(
            r#"{{"version":1,"since_unix":{T0},"older":{{{zero},"idle_joules":0.0,"idle_seconds":0.0}},"hours":[{{"hour":{hour},{zero},"idle_joules":756000.0,"idle_seconds":3600.0}},{{"hour":{},{zero},"idle_joules":36000.0,"idle_seconds":3600.0}}]}}"#,
            hour + 1
        );
        std::fs::write(&path, text).unwrap();
        let now = T0 + HOUR;
        let day = Totals::load(Some(path.clone()), now)
            .payload(now, None)
            .last_24h;
        close(day.energy_wh, 20.0);
        close(day.other_programs_wh, 200.0);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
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
        drop(first);
        let mut second = Totals::load(Some(path.clone()), T0 + 100);
        second.record(counters(8, 0.0, 0.0, 0.0, 0.0), T0 + 100);
        let payload = second.payload(T0 + 100, None);
        assert_eq!(payload.all_time.output_tokens, 50);
        assert_eq!(payload.since_unix, T0);
        drop(second);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn two_nodes_on_one_machine_keep_each_others_totals() {
        let path = scratch("two");
        let mut first = Totals::load(Some(path.clone()), T0);
        let mut second = Totals::load(Some(path.clone()), T0);
        // Both see the same GPU for an hour, and each serves for some of it.
        first.record(counters(1_000, 36_000.0, 360.0, 32_400.0, 3240.0), T0);
        second.record(counters(10, 3_600.0, 36.0, 35_640.0, 3564.0), T0);
        assert!(first.save() && second.save());
        assert_eq!(second.payload(T0, None).all_time.output_tokens, 10);
        drop(first);
        // The first node has ended: the second takes the file over.
        second.record(counters(15, 3_600.0, 36.0, 35_640.0, 3564.0), T0 + 5);
        assert!(second.save());
        drop(second);
        let third = Totals::load(Some(path.clone()), T0 + 60);
        let all = third.payload(T0 + 60, None).all_time;
        assert_eq!(all.output_tokens, 1_015);
        // The hour's 9 Wh of idle draw are counted once.
        close(all.energy_wh, 10.0 + 9.0 + 1.0);
        drop(third);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_node_that_waited_for_weeks_adds_only_its_serving() {
        let path = scratch("weeks");
        let first = Totals::load(Some(path.clone()), T0);
        assert!(write(&path, &Stored::new(T0)));
        let mut second = Totals::load(Some(path.clone()), T0);
        // An hour of serving and one at rest, folded before the first ends.
        second.record(counters(1_000, 36_000.0, 360.0, 0.0, 0.0), T0);
        second.record(
            counters(1_000, 36_000.0, 360.0, 36_000.0, 3600.0),
            T0 + HOUR,
        );
        let later = T0 + (KEPT_HOURS + 5) * HOUR;
        second.record(counters(1_001, 36_000.0, 360.0, 36_000.0, 3600.0), later);
        assert_eq!(second.stored.hours.len(), 1);
        drop(first);
        second.record(counters(1_002, 36_000.0, 360.0, 36_000.0, 3600.0), later);
        let all = second.payload(later, None).all_time;
        assert_eq!(all.output_tokens, 1_002);
        close(all.energy_wh, 10.0);
        drop(second);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_file_that_cannot_be_read_for_now_is_left_alone() {
        let path = scratch("busy");
        // Opening a directory fails like a file a backup holds.
        std::fs::create_dir_all(&path).unwrap();
        let mut totals = Totals::load(Some(path.clone()), T0);
        totals.record(counters(1, 0.0, 0.0, 0.0, 0.0), T0);
        assert!(totals.save());
        assert!(path.is_dir());
        std::fs::remove_dir(&path).unwrap();
        let mut earlier = Stored::new(T0);
        earlier.older.output_tokens = 500;
        assert!(write(&path, &earlier));
        totals.record(counters(3, 0.0, 0.0, 0.0, 0.0), T0 + 5);
        assert_eq!(totals.payload(T0 + 5, None).all_time.output_tokens, 503);
        drop(totals);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn an_unreadable_file_that_cannot_be_moved_yet_is_not_overwritten() {
        use std::os::windows::fs::OpenOptionsExt;
        let path = scratch("held");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        // Held by a program that lets others read it, but not rename it.
        let held = File::options()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        let mut totals = Totals::load(Some(path.clone()), T0);
        drop(held);
        totals.record(counters(1, 0.0, 0.0, 0.0, 0.0), T0);
        assert!(totals.save());
        assert_eq!(
            std::fs::read_to_string(beside(&path, ".unreadable")).unwrap(),
            "not json"
        );
        drop(totals);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn every_unreadable_file_is_kept() {
        let path = scratch("twice");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for text in ["six months", "two minutes"] {
            std::fs::write(&path, text).unwrap();
            drop(Totals::load(Some(path.clone()), T0));
        }
        for (suffix, text) in [
            (".unreadable", "six months"),
            (".unreadable.2", "two minutes"),
        ] {
            assert_eq!(
                std::fs::read_to_string(beside(&path, suffix)).unwrap(),
                text
            );
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_clock_behind_the_totals_does_not_put_them_aside() {
        let path = scratch("clock");
        let mut totals = Totals::load(Some(path.clone()), T0);
        totals.record(counters(42, 0.0, 0.0, 0.0, 0.0), T0);
        assert!(totals.save());
        drop(totals);
        // A machine whose battery is flat starts years in the past.
        let mut early = Totals::load(Some(path.clone()), T0 - 40_000 * HOUR);
        early.record(counters(1, 0.0, 0.0, 0.0, 0.0), T0 - 40_000 * HOUR);
        early.record(counters(2, 0.0, 0.0, 0.0, 0.0), T0 + 60);
        let payload = early.payload(T0 + 60, None);
        assert_eq!(payload.all_time.output_tokens, 44);
        assert_eq!(payload.last_24h.output_tokens, 43);
        assert_eq!(payload.since_unix, T0);
        drop(early);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn an_unreadable_file_is_set_aside_not_overwritten() {
        let path = scratch("broken");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        let mut totals = Totals::load(Some(path.clone()), T0);
        assert_eq!(
            std::fs::read_to_string(beside(&path, ".unreadable")).unwrap(),
            "not json"
        );
        totals.record(counters(1, 0.0, 0.0, 0.0, 0.0), T0);
        assert!(totals.save());
        drop(totals);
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
