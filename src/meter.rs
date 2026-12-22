//! Energy a node spends serving, from its GPU power readings and the local
//! inference observation feed. Ported from mesh-llm #2518's host meter.
//!
//! Each interval between two power samples is counted as busy when an
//! execution ran during any part of it, and as idle otherwise. That gives the
//! idle draw, which keeping the node on costs whether or not it serves, and
//! the energy per 1,000 output tokens on top of that idle draw.
//!
//! The per-token figures only use executions whose whole run was measured:
//! each busy interval's energy is shared among the executions that ran in it,
//! and an execution's tokens count together with its share, or not at all
//! when part of its run fell in a sampling gap, after the sampler went quiet,
//! or in a stretch of the feed that was lost. Tokens and energy therefore
//! always describe the same work. A request that ran while another program was
//! using the GPU is left out too: the sensor cannot tell whose watts are whose.

use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// The host's id for one execution, from the observation feed.
pub type ExecutionId = u64;

/// Samples further apart than this leave a gap rather than an interval: the
/// sampler stalled or restarted, and nothing is known about the time between.
const MAX_SAMPLE_GAP_SECONDS: f64 = 10.0;
/// Idle draw is reported once this much idle time has been measured.
const MIN_IDLE_SECONDS: f64 = 5.0;
/// A GPU keeps its clocks up for a moment after work: an RTX 4070 Ti took 5 s
/// to fall from 148 W back to its idle draw. Idle time this soon after work is
/// the node's doing, never another program's.
const SETTLE_SECONDS: f64 = 30.0;
/// How far back the recent quiet draw looks, so one odd reading is not taken
/// for another program: the same GPU reads anywhere from 6 to 12 W at rest.
const QUIET_SECONDS: f64 = 30.0;

/// One request's share of the busy energy, kept until it can be rated.
#[derive(Debug, Default)]
struct RequestEnergy {
    joules: f64,
    seconds: f64,
    /// Output tokens, from whichever event reports them first.
    tokens: Option<u64>,
    /// Not to be rated: part of its run was not measured (a sampling gap, or
    /// no recent sample when it started or ended), another program was using
    /// the GPU, or it generates no text.
    unmeasured: bool,
    /// The backend is still computing for it.
    computing: bool,
    /// Its terminal event arrived.
    closed: bool,
}

/// Accumulates power samples and request activity into busy and idle energy.
#[derive(Debug, Default)]
pub struct EnergyMeter {
    last_sample: Option<(f64, f64)>,
    requests: HashMap<ExecutionId, RequestEnergy>,
    /// Requests that ran during the interval since the last sample.
    active: HashSet<ExecutionId>,
    busy_seconds: f64,
    /// All busy energy, rated or not, for the running totals.
    busy_joules: f64,
    idle_joules: f64,
    idle_seconds: f64,
    /// The part of the idle time and energy within [`SETTLE_SECONDS`] of work.
    settling_joules: f64,
    settling_seconds: f64,
    /// When the GPU is taken to have settled after the last work.
    settled_at: f64,
    /// The draw lately while the node had nothing to do, settling left out.
    quiet_watts: Option<f64>,
    /// What the GPU draws when nothing uses it, from the running totals.
    resting_watts: Option<f64>,
    /// Output tokens of every request that ended, rated or not.
    served_tokens: u64,
    /// Energy, busy time and tokens of the fully measured requests only.
    rated_joules: f64,
    rated_seconds: f64,
    output_tokens: u64,
}

/// What [`EnergyMeter`] has measured so far.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct EnergyStatusPayload {
    /// Where power readings come from, such as `nvidia-smi`.
    pub source: &'static str,
    /// What keeping the node on draws while nothing uses the GPU: the resting
    /// draw the totals know, or until then the mean while no request ran.
    pub idle_watts: Option<f64>,
    /// Energy per 1,000 output tokens on top of the idle draw.
    pub wh_per_1k_output_tokens: Option<f64>,
    /// Energy per 1,000 output tokens including the idle draw during requests.
    pub wh_per_1k_output_tokens_total: Option<f64>,
    /// Output tokens of the requests whose whole run was measured. Both
    /// per-token rates divide those requests' share of the busy energy by these.
    pub output_tokens: u64,
    /// All measured busy time, including requests left out of the rates.
    pub busy_seconds: f64,
    pub idle_seconds: f64,
}

impl EnergyMeter {
    /// One power reading, `watts` summed over the GPUs, at `seconds` on a
    /// monotonic clock.
    pub fn record_power(&mut self, seconds: f64, watts: f64) {
        if !watts.is_finite() || watts < 0.0 {
            return;
        }
        if let Some((previous_seconds, previous_watts)) = self.last_sample {
            let elapsed = seconds - previous_seconds;
            if elapsed <= 0.0 {
                return;
            }
            if elapsed <= MAX_SAMPLE_GAP_SECONDS {
                let joules = (previous_watts + watts) / 2.0 * elapsed;
                if self.active.is_empty() {
                    self.idle_joules += joules;
                    self.idle_seconds += elapsed;
                    if previous_seconds < self.settled_at {
                        self.settling_joules += joules;
                        self.settling_seconds += elapsed;
                    } else {
                        let now = joules / elapsed;
                        let before = self.quiet_watts.unwrap_or(now);
                        let weight = 1.0 - (-elapsed / QUIET_SECONDS).exp();
                        self.quiet_watts = Some(before + (now - before) * weight);
                    }
                } else {
                    self.settled_at = seconds + SETTLE_SECONDS;
                    self.busy_seconds += elapsed;
                    self.busy_joules += joules;
                    let share = 1.0 / self.active.len() as f64;
                    for request in &self.active {
                        if let Some(energy) = self.requests.get_mut(request) {
                            energy.joules += joules * share;
                            energy.seconds += elapsed * share;
                        }
                    }
                }
            } else {
                // Nothing is known about the gap, so neither is what the
                // requests running through it cost.
                for request in &self.active {
                    if let Some(energy) = self.requests.get_mut(request) {
                        energy.unmeasured = true;
                    }
                }
            }
        }
        self.last_sample = Some((seconds, watts));
        // A request that stopped computing has had its last interval counted.
        let settled: Vec<ExecutionId> = self
            .active
            .iter()
            .filter(|request| {
                self.requests
                    .get(request)
                    .is_none_or(|energy| !energy.computing)
            })
            .copied()
            .collect();
        for request in settled {
            self.active.remove(&request);
            if self
                .requests
                .get(&request)
                .is_some_and(|energy| energy.closed)
            {
                self.rate(&request);
            }
        }
    }

    pub fn request_started(&mut self, request: ExecutionId, seconds: f64) {
        let measured = self.sampled_recently(seconds) && !self.others_use_the_gpu();
        let energy = self.requests.entry(request).or_default();
        energy.computing = true;
        energy.unmeasured |= !measured;
        self.active.insert(request);
    }

    /// The backend stopped computing for `request`. The interval this happens
    /// in stays busy: part of it was.
    pub fn compute_finished(&mut self, request: &ExecutionId) {
        if let Some(energy) = self.requests.get_mut(request) {
            energy.computing = false;
        }
    }

    /// `request` is over: no later event can report its tokens again. It is
    /// rated once the interval it ended in is counted, which the next sample
    /// does; with no recent sample, none may come, and it is left out.
    pub fn request_closed(&mut self, request: &ExecutionId, seconds: f64) {
        let measured = self.sampled_recently(seconds);
        self.close(request, measured);
    }

    fn close(&mut self, request: &ExecutionId, measured: bool) {
        let Some(energy) = self.requests.get_mut(request) else {
            return;
        };
        energy.computing = false;
        energy.closed = true;
        energy.unmeasured |= !measured;
        if !measured || !self.active.contains(request) {
            self.active.remove(request);
            self.rate(request);
        }
    }

    /// `request` generates no text (an embedding, for one): its energy counts
    /// in the totals but says nothing about what an output token costs.
    pub fn leave_out_of_rates(&mut self, request: &ExecutionId) {
        if let Some(energy) = self.requests.get_mut(request) {
            energy.unmeasured = true;
        }
    }

    /// Keeps a request's output tokens, whichever event reports them first.
    pub fn tokens_completed(&mut self, request: ExecutionId, completion_tokens: u64) {
        if let Some(energy) = self.requests.get_mut(&request) {
            energy.tokens.get_or_insert(completion_tokens);
        }
    }

    /// Adds a finished request to the rates if its whole run was measured.
    fn rate(&mut self, request: &ExecutionId) {
        let Some(energy) = self.requests.remove(request) else {
            return;
        };
        self.served_tokens += energy.tokens.unwrap_or(0);
        if let Some(tokens) = energy.tokens
            && !energy.unmeasured
        {
            self.rated_joules += energy.joules;
            self.rated_seconds += energy.seconds;
            self.output_tokens += tokens;
        }
    }

    /// Everything measured since the meter started, whether or not it could
    /// be rated: what the running totals add up.
    pub fn counters(&self) -> crate::totals::Counters {
        crate::totals::Counters {
            output_tokens: self.served_tokens,
            busy_joules: self.busy_joules,
            busy_seconds: self.busy_seconds,
            idle_joules: self.idle_joules,
            idle_seconds: self.idle_seconds,
            settling_joules: self.settling_joules,
            settling_seconds: self.settling_seconds,
        }
    }

    /// What the GPU draws when nothing uses it, as the running totals know it.
    pub fn set_resting_watts(&mut self, watts: Option<f64>) {
        self.resting_watts = watts;
    }

    /// Before its last work, the node saw the GPU draw more than it does at
    /// rest: another program is using it.
    fn others_use_the_gpu(&self) -> bool {
        match (self.quiet_watts, self.resting_watts) {
            (Some(quiet), Some(resting)) => crate::totals::others_watts(quiet, resting) > 0.0,
            _ => false,
        }
    }

    fn sampled_recently(&self, seconds: f64) -> bool {
        self.last_sample
            .is_some_and(|(sampled, _)| seconds - sampled <= MAX_SAMPLE_GAP_SECONDS)
    }

    pub fn status(&self, source: &'static str) -> EnergyStatusPayload {
        let idle_watts = self.resting_watts.or_else(|| {
            (self.idle_seconds >= MIN_IDLE_SECONDS).then(|| self.idle_joules / self.idle_seconds)
        });
        let per_1k_tokens = |joules: f64| {
            (self.output_tokens > 0).then(|| joules / 3600.0 / (self.output_tokens as f64 / 1000.0))
        };
        EnergyStatusPayload {
            source,
            idle_watts,
            wh_per_1k_output_tokens: idle_watts.and_then(|idle| {
                per_1k_tokens((self.rated_joules - idle * self.rated_seconds).max(0.0))
            }),
            wh_per_1k_output_tokens_total: per_1k_tokens(self.rated_joules),
            output_tokens: self.output_tokens,
            busy_seconds: self.busy_seconds,
            idle_seconds: self.idle_seconds,
        }
    }
}

impl EnergyMeter {
    /// The feed lost events: what ran through the loss can't be rated, so
    /// every execution running now is left out of the rates.
    pub fn lose_track_of_running(&mut self) {
        for energy in self.requests.values_mut() {
            energy.unmeasured = true;
        }
    }

    /// Every execution a feed snapshot says is running, and whether it still
    /// computes. This meter may not have seen them start: they make intervals
    /// busy, but are never rated. A request the snapshot no longer has ended
    /// while events were lost: its end will never arrive, so it is closed here.
    pub fn resync(&mut self, executions: impl IntoIterator<Item = (ExecutionId, bool)>) {
        let running: HashMap<ExecutionId, bool> = executions.into_iter().collect();
        let ended: Vec<ExecutionId> = self
            .requests
            .iter()
            .filter(|(request, energy)| !energy.closed && !running.contains_key(request))
            .map(|(request, _)| *request)
            .collect();
        for request in ended {
            self.leave_out_of_rates(&request);
            self.close(&request, true);
        }
        for (execution, computing) in running {
            let energy = self.requests.entry(execution).or_default();
            energy.unmeasured = true;
            energy.computing = computing;
            if computing {
                self.active.insert(execution);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = "test";

    /// One sample a second from `from` to `to` inclusive, all at `watts`.
    fn samples(meter: &mut EnergyMeter, from: u32, to: u32, watts: f64) {
        for second in from..=to {
            meter.record_power(f64::from(second), watts);
        }
    }

    #[test]
    fn idle_draw_needs_enough_idle_time_and_no_tokens_means_no_rate() {
        let mut meter = EnergyMeter::default();
        samples(&mut meter, 0, 3, 10.0);
        assert_eq!(meter.status(SOURCE).idle_watts, None);
        samples(&mut meter, 4, 10, 10.0);
        let status = meter.status(SOURCE);
        assert_eq!(status.idle_watts, Some(10.0));
        assert_eq!(status.idle_seconds, 10.0);
        assert_eq!(status.wh_per_1k_output_tokens, None);
        assert_eq!(status.wh_per_1k_output_tokens_total, None);
    }

    #[test]
    fn serving_energy_is_split_into_idle_draw_and_what_tokens_add() {
        let mut meter = EnergyMeter::default();
        let request = 1;
        samples(&mut meter, 0, 10, 10.0);
        meter.request_started(request, 10.0);
        // [10, 11] averages 10 W and 110 W; then nine seconds at 110 W.
        samples(&mut meter, 11, 19, 110.0);
        meter.tokens_completed(request, 1_000);
        meter.request_closed(&request, 19.5);
        // The interval it ended in is counted, then it is rated.
        meter.record_power(20.0, 110.0);

        let status = meter.status(SOURCE);
        assert_eq!(status.idle_watts, Some(10.0));
        assert_eq!(status.busy_seconds, 10.0);
        assert_eq!(status.output_tokens, 1_000);
        let total = status.wh_per_1k_output_tokens_total.unwrap();
        let above_idle = status.wh_per_1k_output_tokens.unwrap();
        assert!((total - 1_050.0 / 3_600.0).abs() < 1e-9, "{total}");
        assert!((above_idle - 950.0 / 3_600.0).abs() < 1e-9, "{above_idle}");
    }

    #[test]
    fn totals_count_every_request_and_all_busy_energy() {
        let mut meter = EnergyMeter::default();
        samples(&mut meter, 0, 10, 10.0);
        // Started with no recent sample, so it is never rated.
        meter.request_started(1, 30.0);
        samples(&mut meter, 31, 35, 110.0);
        meter.tokens_completed(1, 500);
        meter.request_closed(&1, 35.5);
        meter.record_power(36.0, 110.0);

        let status = meter.status(SOURCE);
        assert_eq!(status.output_tokens, 0);
        let counters = meter.counters();
        assert_eq!(counters.output_tokens, 500);
        assert_eq!(counters.busy_seconds, 5.0);
        assert!(
            (counters.busy_joules - 550.0).abs() < 1e-9,
            "{}",
            counters.busy_joules
        );
        assert_eq!(counters.idle_seconds, 10.0);
    }

    #[test]
    fn an_interval_a_request_touched_counts_as_busy() {
        let mut meter = EnergyMeter::default();
        let request = 2;
        meter.record_power(0.0, 50.0);
        meter.request_started(request, 0.2);
        meter.request_closed(&request, 0.3);
        meter.record_power(1.0, 50.0);
        meter.record_power(2.0, 50.0);
        let status = meter.status(SOURCE);
        assert_eq!(status.busy_seconds, 1.0);
        assert_eq!(status.idle_seconds, 1.0);
    }

    #[test]
    fn idle_time_right_after_work_is_kept_apart() {
        let mut meter = EnergyMeter::default();
        samples(&mut meter, 0, 10, 10.0);
        meter.request_started(1, 10.0);
        meter.record_power(11.0, 100.0);
        meter.request_closed(&1, 11.5);
        meter.record_power(12.0, 100.0);
        // 60 s idle: the first 30 fall within the settling time.
        samples(&mut meter, 13, 72, 10.0);
        let counters = meter.counters();
        assert_eq!(counters.busy_seconds, 2.0);
        assert_eq!(counters.idle_seconds, 70.0);
        assert_eq!(counters.settling_seconds, 30.0);
        // [12, 13] averages 100 W and 10 W, then 29 s at 10 W.
        assert!((counters.settling_joules - 345.0).abs() < 1e-9);
    }

    #[test]
    fn a_request_served_while_another_program_uses_the_gpu_is_not_rated() {
        let mut meter = meter_with_a_rate();
        meter.set_resting_watts(Some(10.0));
        let before = meter.status(SOURCE);
        // A game: 200 W with nothing for the node to do, long after its work.
        samples(&mut meter, 21, 200, 200.0);
        meter.request_started(8, 200.0);
        samples(&mut meter, 201, 209, 250.0);
        meter.tokens_completed(8, 2_000);
        meter.request_closed(&8, 209.5);
        meter.record_power(210.0, 250.0);
        let during = meter.status(SOURCE);
        assert_eq!(during.output_tokens, before.output_tokens);
        assert_eq!(during.idle_watts, Some(10.0));
        assert_eq!(
            during.wh_per_1k_output_tokens,
            before.wh_per_1k_output_tokens
        );
        assert_eq!(meter.counters().output_tokens, 3_000);

        // The game closes; once the draw is back at rest, requests count again.
        samples(&mut meter, 211, 500, 10.0);
        meter.request_started(9, 500.0);
        samples(&mut meter, 501, 509, 110.0);
        meter.tokens_completed(9, 1_000);
        meter.request_closed(&9, 509.5);
        meter.record_power(510.0, 110.0);
        assert_eq!(
            meter.status(SOURCE).output_tokens,
            before.output_tokens + 1_000
        );
    }

    #[test]
    fn a_busy_node_does_not_take_its_own_cooling_down_for_a_game() {
        let mut meter = EnergyMeter::default();
        meter.set_resting_watts(Some(10.0));
        samples(&mut meter, 0, 60, 10.0);
        // A request every 10 s, the GPU still at 50 W in between.
        let mut now = 60;
        for request in 1..=30 {
            meter.request_started(request, f64::from(now));
            samples(&mut meter, now + 1, now + 4, 150.0);
            meter.tokens_completed(request, 100);
            meter.request_closed(&request, f64::from(now) + 4.5);
            samples(&mut meter, now + 5, now + 10, 50.0);
            now += 10;
        }
        assert_eq!(meter.status(SOURCE).output_tokens, 3_000);
    }

    #[test]
    fn gaps_and_impossible_readings_are_not_integrated() {
        let mut meter = EnergyMeter::default();
        meter.record_power(0.0, 10.0);
        meter.record_power(60.0, 10.0);
        meter.record_power(61.0, f64::NAN);
        meter.record_power(61.0, -5.0);
        meter.record_power(62.0, 10.0);
        assert_eq!(meter.status(SOURCE).idle_seconds, 2.0);
    }

    /// A rate from one request: 1,000 tokens over ten seconds at 110 W, after ten
    /// idle seconds at 10 W.
    fn meter_with_a_rate() -> EnergyMeter {
        let mut meter = EnergyMeter::default();
        let request = 3;
        samples(&mut meter, 0, 10, 10.0);
        meter.request_started(request, 10.0);
        samples(&mut meter, 11, 19, 110.0);
        meter.tokens_completed(request, 1_000);
        meter.request_closed(&request, 19.5);
        meter.record_power(20.0, 110.0);
        meter
    }

    #[test]
    fn a_long_stream_stays_busy_until_its_terminal_event() {
        // 4,096 tokens at 2 tokens/s run well past half an hour.
        let mut meter = EnergyMeter::default();
        let stream = 4;
        samples(&mut meter, 0, 10, 10.0);
        meter.request_started(stream, 10.0);
        samples(&mut meter, 11, 2_058, 110.0);
        meter.tokens_completed(stream, 4_096);
        meter.request_closed(&stream, 2_058.5);
        meter.record_power(2_059.0, 110.0);
        let status = meter.status(SOURCE);
        assert_eq!(status.idle_seconds, 10.0);
        assert_eq!(status.busy_seconds, 2_049.0);
        assert_eq!(status.output_tokens, 4_096);
    }

    #[test]
    fn tokens_produced_after_the_sampler_stops_leave_the_rate_alone() {
        let mut meter = meter_with_a_rate();
        let before = meter.status(SOURCE);
        // The sampler's last reading was at 20 s; these requests run without any.
        for start in [30.0, 60.0, 90.0] {
            let request = 5;
            meter.request_started(request, start);
            meter.tokens_completed(request, 5_000);
            meter.request_closed(&request, start + 20.0);
        }
        assert_eq!(meter.status(SOURCE), before);
        assert!(meter.requests.is_empty() && meter.active.is_empty());
    }

    #[test]
    fn a_request_running_through_a_sampling_gap_is_left_out_of_the_rate() {
        let mut meter = meter_with_a_rate();
        let before = meter.status(SOURCE);
        let request = 6;
        meter.request_started(request, 20.5);
        meter.record_power(21.0, 110.0);
        // The sampler stalls past the gap limit, then resumes.
        meter.record_power(40.0, 110.0);
        samples(&mut meter, 41, 45, 110.0);
        meter.tokens_completed(request, 2_000);
        meter.request_closed(&request, 45.5);
        meter.record_power(46.0, 110.0);
        let after = meter.status(SOURCE);
        assert_eq!(after.output_tokens, before.output_tokens);
        assert_eq!(
            after.wh_per_1k_output_tokens,
            before.wh_per_1k_output_tokens
        );
        assert_eq!(
            after.wh_per_1k_output_tokens_total,
            before.wh_per_1k_output_tokens_total
        );
        // Its measured intervals still count as busy time.
        assert_eq!(after.busy_seconds, before.busy_seconds + 7.0);
    }

    #[test]
    fn concurrent_requests_share_the_energy_of_the_intervals_they_ran_in() {
        let mut meter = EnergyMeter::default();
        samples(&mut meter, 0, 10, 10.0);
        let first = 7;
        let second = 8;
        meter.request_started(first, 10.0);
        meter.request_started(second, 10.0);
        samples(&mut meter, 11, 20, 210.0);
        meter.tokens_completed(first, 300);
        meter.tokens_completed(second, 700);
        meter.request_closed(&first, 20.5);
        meter.request_closed(&second, 20.5);
        meter.record_power(21.0, 210.0);
        let status = meter.status(SOURCE);
        assert_eq!(status.output_tokens, 1_000);
        // [10, 11] averages 10 W and 210 W, then ten seconds at 210 W: 2,210 J for
        // the 1,000 tokens of both requests together.
        let total = status.wh_per_1k_output_tokens_total.unwrap();
        assert!((total - 2_210.0 / 3_600.0).abs() < 1e-9, "{total}");
    }

    #[test]
    fn a_loss_leaves_what_was_running_out_of_the_rates() {
        let mut meter = meter_with_a_rate();
        let before = meter.status(SOURCE);
        meter.request_started(77, 20.5);
        meter.record_power(21.0, 110.0);
        meter.lose_track_of_running();
        meter.tokens_completed(77, 2_000);
        meter.request_closed(&77, 21.5);
        meter.record_power(22.0, 110.0);
        assert_eq!(meter.status(SOURCE).output_tokens, before.output_tokens);
    }

    #[test]
    fn a_request_whose_end_was_lost_does_not_stay_running() {
        let mut meter = meter_with_a_rate();
        let before = meter.status(SOURCE);
        meter.request_started(77, 20.5);
        samples(&mut meter, 21, 25, 110.0);
        // The snapshot after the loss no longer has 77.
        meter.lose_track_of_running();
        meter.resync([]);
        samples(&mut meter, 26, 36, 10.0);
        assert!(meter.requests.is_empty() && meter.active.is_empty());
        let after = meter.status(SOURCE);
        // Busy through the interval it was found gone in, idle after that.
        assert_eq!(after.busy_seconds, before.busy_seconds + 6.0);
        assert_eq!(after.idle_seconds, before.idle_seconds + 10.0);
        assert_eq!(after.output_tokens, before.output_tokens);
    }

    #[test]
    fn a_snapshot_says_when_a_running_request_stopped_computing() {
        let mut meter = EnergyMeter::default();
        samples(&mut meter, 0, 10, 10.0);
        meter.request_started(5, 10.0);
        meter.lose_track_of_running();
        meter.resync([(5, false)]);
        samples(&mut meter, 11, 20, 10.0);
        let status = meter.status(SOURCE);
        assert_eq!(status.busy_seconds, 1.0);
        assert_eq!(status.idle_seconds, 19.0);
    }

    #[test]
    fn executions_from_a_snapshot_keep_the_node_busy_but_are_never_rated() {
        let mut meter = EnergyMeter::default();
        samples(&mut meter, 0, 10, 10.0);
        meter.resync([(5, true)]);
        samples(&mut meter, 11, 15, 110.0);
        meter.tokens_completed(5, 500);
        meter.request_closed(&5, 15.5);
        meter.record_power(16.0, 110.0);
        let status = meter.status(SOURCE);
        assert_eq!(status.busy_seconds, 6.0);
        assert_eq!(status.output_tokens, 0);
    }
}
