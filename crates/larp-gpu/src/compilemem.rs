//! What the driver's shader compiler takes while the title loads, and the
//! number of compiles allowed at once, which follows from it.
//!
//! It sits on the make path (`pipeline::make`) and asks `crate::memguard`
//! before a worker hands a program to the driver.
//!
//! The driver compiles inside our process, on the pipeline workers' threads,
//! and a large program takes gigabytes. With a dozen workers compiling
//! together the in-process compiler can be left with nothing, and an
//! allocation failure there ends the process and cannot be caught, so a
//! compile starts only while the free memory it would leave stays over the
//! floor (`crate::memguard`). `LARP_COMPILE_MEMORY=0` leaves the admission
//! out (compiles are still measured and logged).
//!
//! What a compile takes is learned: the process's private bytes are sampled
//! every 250 ms around the compiles running, starting from a conservative
//! first guess of 1 GiB. A refused compile is not lost: the pipeline's maker
//! queues it again a second later (`pipeline::make`).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, Once};
use std::time::{Duration, Instant};

use crate::memguard::{Figures, Floors, Verdict};

const MB: u64 = 1 << 20;

/// What a compile is expected to take before any is measured.
pub(crate) const FIRST_GUESS: u64 = 1 << 30;
/// The learned figure stays between these.
const LEAST: u64 = 256 * MB;
const MOST: u64 = 6 << 30;
/// Compiles measured before the guess gives way to the measured figure.
const TRUSTED_AFTER: u64 = 4;
/// How often the process's memory is looked at (milliseconds).
const SAMPLE_MS: u64 = 250;
/// The log line comes this often while compiles run or have started.
const LINE_MS: u64 = 5_000;
/// How long a pipeline worker waits to be let start before the compile is
/// put off (the pipeline is queued again a second later); any other thread (a
/// draw that cannot wait) waits less.
const WAIT_WORKER: Duration = Duration::from_secs(10);
const WAIT_OTHER: Duration = Duration::from_millis(1000);

/// Whether compiles are admitted by memory (`LARP_COMPILE_MEMORY`, on).
fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("LARP_COMPILE_MEMORY").is_none_or(|v| v != "0");
        tracing::info!(
            on,
            "compile memory: a driver compile starts only while the free memory it would leave stays over the floor (first guess {} MB each, then learned); when there is room for only one, they go one at a time (LARP_COMPILE_MEMORY=0 turns it off)",
            FIRST_GUESS >> 20
        );
        on
    })
}

/// What compiles are expected to take, from what they took.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Estimator {
    samples: u64,
    /// Running average of the measured figures.
    mean: f64,
    /// The biggest lately: it falls by a twentieth with each new sample.
    peak: f64,
}

impl Estimator {
    pub(crate) fn record(&mut self, bytes: u64) {
        let b = bytes as f64;
        self.samples += 1;
        self.mean = if self.samples == 1 {
            b
        } else {
            self.mean * 0.8 + b * 0.2
        };
        self.peak = (self.peak * 0.95).max(b);
    }

    /// Bytes one compile is expected to take.
    pub(crate) fn expected(&self) -> u64 {
        if self.samples < TRUSTED_AFTER {
            return FIRST_GUESS.max(self.peak as u64).min(MOST);
        }
        ((self.mean * 1.5).max(self.peak * 0.5) as u64).clamp(LEAST, MOST)
    }
}

/// Whether one more compile may start.
pub(crate) fn admit(
    figures: Option<Figures>,
    floors: Floors,
    running: usize,
    expected: u64,
    just_failed: bool,
) -> Verdict {
    let mut verdict = crate::memguard::decide(running, expected, figures, floors);
    if verdict == Verdict::Allow && just_failed && running > 0 {
        verdict = Verdict::Throttle;
    }
    verdict
}

/// One compile in progress.
struct Running {
    id: u64,
    name: String,
    private_at_start: u64,
    peak_private: u64,
    /// The most compiles that ran with this one (itself included).
    overlap: u64,
}

#[derive(Default)]
struct State {
    running: Vec<Running>,
    next_id: u64,
    estimator: Estimator,
    started: u64,
    finished: u64,
    most_at_once: u64,
    waited: u64,
    waited_ms: u64,
    deferred: u64,
    biggest: Vec<(u64, String)>,
    started_since_line: u64,
}

impl State {
    fn try_start(
        &mut self,
        name: &str,
        figures: Option<Figures>,
        floors: Floors,
        private: u64,
        gated: bool,
        just_failed: bool,
    ) -> (Verdict, u64) {
        let mut verdict = if gated {
            admit(
                figures,
                floors,
                self.running.len(),
                self.estimator.expected(),
                just_failed,
            )
        } else {
            Verdict::Allow
        };
        if verdict == Verdict::Throttle && self.running.is_empty() {
            verdict = Verdict::Allow;
        }
        let id = self.next_id;
        if verdict == Verdict::Allow {
            self.next_id += 1;
            self.started += 1;
            self.started_since_line += 1;
            self.running.push(Running {
                id,
                name: name.to_owned(),
                private_at_start: private,
                peak_private: private,
                overlap: 1,
            });
            let n = self.running.len() as u64;
            self.most_at_once = self.most_at_once.max(n);
            for r in &mut self.running {
                r.overlap = r.overlap.max(n);
            }
        }
        (verdict, id)
    }

    fn finish(&mut self, id: u64, private_now: u64) -> Option<u64> {
        let at = self.running.iter().position(|r| r.id == id)?;
        let r = self.running.swap_remove(at);
        self.finished += 1;
        let peak = r.peak_private.max(private_now);
        let took = peak.saturating_sub(r.private_at_start) / r.overlap.max(1);
        self.estimator.record(took);
        self.biggest.push((took, r.name));
        self.biggest.sort_by_key(|b| std::cmp::Reverse(b.0));
        self.biggest.truncate(3);
        Some(took)
    }

    fn sample(&mut self, private: u64) {
        for r in &mut self.running {
            r.peak_private = r.peak_private.max(private);
        }
    }
}

struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}

fn gate() -> &'static Gate {
    static GATE: OnceLock<Gate> = OnceLock::new();
    static SAMPLER: Once = Once::new();
    let g = GATE.get_or_init(|| Gate {
        state: Mutex::new(State::default()),
        changed: Condvar::new(),
    });
    SAMPLER.call_once(|| {
        if let Err(e) = std::thread::Builder::new()
            .name("larp-compile-memory".into())
            .spawn(sampler)
        {
            tracing::warn!(error = %e, "no compile memory sampler");
        }
    });
    g
}

/// A compile that may run; dropping it measures it and lets a waiting one
/// start.
pub(crate) struct Permit {
    id: u64,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let g = gate();
        let private = process_memory().private;
        g.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish(self.id, private);
        g.changed.notify_all();
    }
}

/// Asks to start a driver compile of the program `name` (its hash). `None`:
/// not now, for the PC's memory (the maker queues the pipeline again later).
pub(crate) fn begin(name: &str) -> Option<Permit> {
    let g = gate();
    let floors = crate::memguard::floors();
    let gated = on();
    let worker = std::thread::current()
        .name()
        .is_some_and(|n| n.starts_with("larp-pipelines-"));
    let patience = if worker { WAIT_WORKER } else { WAIT_OTHER };
    let began = Instant::now();
    let mut waited = false;
    let mut state = g.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let figures = crate::memguard::figures_now();
        let private = process_memory().private;
        let (verdict, id) = state.try_start(
            name,
            figures,
            floors,
            private,
            gated,
            false,
        );
        if verdict == Verdict::Allow {
            if waited {
                state.waited += 1;
                state.waited_ms += began.elapsed().as_millis() as u64;
            }
            return Some(Permit { id });
        }
        let impatient = !worker && began.elapsed() >= patience;
        if (verdict.refuses() && (state.running.is_empty() || began.elapsed() >= patience))
            || impatient
        {
            if waited {
                state.waited += 1;
                state.waited_ms += began.elapsed().as_millis() as u64;
            }
            state.deferred += 1;
            drop(state);
            crate::memguard::refuse_compile(name, verdict, figures);
            return None;
        }
        waited = true;
        state = g
            .changed
            .wait_timeout(state, Duration::from_millis(200))
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// The process's memory: private bytes (committed, ours alone) and the
/// working set.
#[derive(Clone, Copy, Default)]
pub(crate) struct Process {
    pub(crate) private: u64,
    pub(crate) working: u64,
}

pub(crate) fn process_memory() -> Process {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure (the extended one starts
    // with the plain one, which the call takes by pointer and size).
    let ok =
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb) } != 0;
    if ok {
        Process {
            private: c.PrivateUsage as u64,
            working: c.WorkingSetSize as u64,
        }
    } else {
        Process::default()
    }
}

fn sampler() {
    let mut last_line = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(SAMPLE_MS));
        let g = gate();
        let private = process_memory().private;
        g.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sample(private);
        if last_line.elapsed() >= Duration::from_millis(LINE_MS) {
            last_line = Instant::now();
            line(g);
        }
    }
}

static LINES: AtomicU64 = AtomicU64::new(0);

fn line(g: &Gate) {
    let p = process_memory();
    let sys = crate::memguard::figures_now();
    let text = {
        let mut s = g.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.running.is_empty() && s.started_since_line == 0 {
            return;
        }
        s.started_since_line = 0;
        let biggest: Vec<String> = s
            .biggest
            .iter()
            .map(|(b, n)| format!("{n} {} MB", b >> 20))
            .collect();
        format!(
            "{} running (most at once {}), {} started, {} finished, {} waited to start ({} ms in all), {} put off after waiting; \
             one is expected to take {} MB (first guess {} MB; learned from {}: the mean {} MB, the biggest lately {} MB); \
             biggest measured: {}",
            s.running.len(),
            s.most_at_once,
            s.started,
            s.finished,
            s.waited,
            s.waited_ms,
            s.deferred,
            s.estimator.expected() >> 20,
            FIRST_GUESS >> 20,
            s.estimator.samples,
            (s.estimator.mean as u64) >> 20,
            (s.estimator.peak as u64) >> 20,
            if biggest.is_empty() {
                "none yet".to_owned()
            } else {
                biggest.join(", ")
            },
        )
    };
    let mb = |b: u64| b >> 20;
    let n = LINES.fetch_add(1, Ordering::Relaxed) + 1;
    tracing::info!(
        n,
        pressured = crate::memguard::pressured(),
        "compile memory: process {} MB private, {} MB in memory; the PC has {} MB free; compiles: {text}",
        mb(p.private),
        mb(p.working),
        sys.map_or(0, |f| mb(f.free_physical)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn figures(free_physical: u64) -> Option<Figures> {
        Some(Figures {
            physical: 31 * GB,
            free_physical,
        })
    }

    fn floors() -> Floors {
        crate::memguard::floors_of(None)
    }

    fn start(s: &mut State, name: &str, f: Option<Figures>, private: u64) -> Verdict {
        s.try_start(name, f, floors(), private, true, false).0
    }

    #[test]
    fn the_first_guess_is_one_gb_until_four_are_measured() {
        let mut e = Estimator::default();
        assert_eq!(e.expected(), GB);
        for _ in 0..3 {
            e.record(100 * MB);
        }
        assert_eq!(e.expected(), GB, "three small ones do not lower a guess");
        e.record(100 * MB);
        assert_eq!(e.expected(), LEAST, "measured, and not under the least");
        let mut big = Estimator::default();
        for _ in 0..4 {
            big.record(2 * GB);
        }
        assert_eq!(big.expected(), 3 * GB, "the mean and a half");
    }

    #[test]
    fn a_big_compile_raises_the_expectation_at_once() {
        let mut e = Estimator::default();
        e.record(3 * GB);
        assert_eq!(e.expected(), 3 * GB);
        for _ in 0..10 {
            e.record(200 * MB);
        }
        let after = e.expected();
        assert!(
            (256 * MB..3 * GB).contains(&after),
            "it falls as small ones are measured: {after}"
        );
        let mut huge = Estimator::default();
        huge.record(100 * GB);
        assert_eq!(huge.expected(), 6 * GB, "and has a ceiling");
    }

    #[test]
    fn none_running_asks_only_the_floors() {
        assert_eq!(
            admit(figures(4 * GB), floors(), 0, GB, false),
            Verdict::Allow
        );
        assert_eq!(
            admit(figures(2 * GB), floors(), 0, GB, false),
            Verdict::Throttle
        );
        assert_eq!(admit(figures(GB), floors(), 0, GB, false), Verdict::Refuse);
    }

    #[test]
    fn the_cost_of_the_running_ones_is_taken_off_the_free_memory() {
        assert_eq!(
            admit(figures(8 * GB), floors(), 5, GB, false),
            Verdict::Allow
        );
        assert_eq!(
            admit(figures(8 * GB), floors(), 6, GB, false),
            Verdict::Throttle
        );
        assert_eq!(
            admit(figures(8 * GB), floors(), 7, GB, false),
            Verdict::Refuse
        );
    }

    #[test]
    fn unknown_figures_and_off_floors_admit() {
        assert_eq!(admit(None, floors(), 12, 6 * GB, false), Verdict::Allow);
        let off = crate::memguard::floors_of(Some("0"));
        assert_eq!(admit(figures(0), off, 12, 6 * GB, false), Verdict::Allow);
    }

    #[test]
    fn an_allocation_that_just_failed_lets_no_second_compile_start() {
        let f = figures(20 * GB);
        assert_eq!(
            admit(f, floors(), 0, GB, true),
            Verdict::Allow,
            "one always runs"
        );
        let second = admit(f, floors(), 1, GB, true);
        assert_eq!(second, Verdict::Throttle);
        assert!(!second.refuses());
        assert_eq!(admit(f, floors(), 1, GB, false), Verdict::Allow);
        let mut s = State::default();
        assert_eq!(
            s.try_start("a", f, floors(), 0, true, true).0,
            Verdict::Allow
        );
        assert_eq!(
            s.try_start("b", f, floors(), 0, true, true).0,
            Verdict::Throttle
        );
        assert_eq!(
            s.try_start("c", f, floors(), 0, false, true).0,
            Verdict::Allow
        );
    }

    #[test]
    fn the_state_starts_compiles_until_the_rule_says_wait_and_one_always_runs() {
        let mut s = State::default();
        let f = figures(20 * GB);
        let mut started = 0;
        while start(&mut s, "p", f, 0) == Verdict::Allow {
            started += 1;
            assert!(started < 100);
        }
        // 20 GiB free, 1 GiB each, 1 GiB floor: 18 leave room for two.
        assert_eq!(started, 18);
        assert_eq!(s.running.len(), 18);
        let mut low = State::default();
        let short = figures(2 * GB);
        assert_eq!(
            start(&mut low, "a", short, 0),
            Verdict::Allow,
            "one always runs"
        );
        let second = start(&mut low, "b", short, 0);
        assert_eq!(
            second,
            Verdict::Refuse,
            "the second would leave less than the floor"
        );
        assert!(second.refuses());
        assert!(start(&mut State::default(), "c", figures(GB), 0).refuses());
        let mut dear = State::default();
        dear.estimator.record(6 * GB);
        assert_eq!(start(&mut dear, "q", figures(20 * GB), 0), Verdict::Allow);
        let mut off = State::default();
        for _ in 0..20 {
            assert_eq!(
                off.try_start("p", figures(GB), floors(), 0, false, false).0,
                Verdict::Allow
            );
        }
    }

    #[test]
    fn a_finished_compile_is_measured_by_its_peak_shared_among_the_overlapping() {
        let mut s = State::default();
        let f = figures(40 * GB);
        start(&mut s, "a", f, 10 * GB);
        start(&mut s, "b", f, 10 * GB);
        s.sample(14 * GB);
        s.sample(12 * GB);
        let id = s.running[0].id;
        assert_eq!(s.finish(id, 11 * GB), Some(2 * GB));
        assert_eq!(s.finish(id, 11 * GB), None, "once");
        assert_eq!(s.finished, 1);
        assert_eq!(s.biggest, vec![(2 * GB, "a".to_owned())]);
        let mut alone = State::default();
        start(&mut alone, "c", f, GB);
        let id = alone.running[0].id;
        assert_eq!(alone.finish(id, 2 * GB), Some(GB));
    }

    #[test]
    fn the_biggest_three_are_kept() {
        let mut s = State::default();
        let f = figures(40 * GB);
        for (i, size) in [1u64, 5, 3, 4, 2].into_iter().enumerate() {
            start(&mut s, &format!("p{i}"), f, 0);
            let id = s.running[0].id;
            s.finish(id, size * GB);
        }
        let sizes: Vec<u64> = s.biggest.iter().map(|b| b.0 / GB).collect();
        assert_eq!(sizes, vec![5, 4, 3]);
    }

    #[test]
    fn begin_lets_one_compile_run_and_frees_the_gate_when_it_ends() {
        let permit = begin("a test");
        assert!(permit.is_some(), "plenty of memory in the test process");
        drop(permit);
    }
}
