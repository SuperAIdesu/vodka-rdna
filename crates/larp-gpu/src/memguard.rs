//! The floors the driver's shader compiles are held to, and what a refused
//! compile is told to its maker.
//!
//! It sits beside the pressure switch of `crate::residency`, which it does
//! not replace: that switch limits optional work (texture prefetch, idle
//! upload storage) from the same system figures; this is the admission of one
//! thing that cannot be undone half way, a compile inside the driver.
//!
//! Why: on this machine the compiler is RADV's ACO/LLVM, running in our own
//! process and taking from the same unified pool as the title's framebuffers.
//! A large program takes gigabytes; where it finds none the allocation fails
//! inside a driver library, which cannot be caught and ends the process. So
//! before the driver is asked to compile, the memory that would be left is
//! looked at (`crate::compilemem`), and a compile that would leave too little
//! is put off rather than attempted.
//!
//! Available physical memory is the hard figure: under wine
//! `GlobalMemoryStatusEx` reports the host's `MemAvailable`, and the title
//! itself commits tens of gigabytes, so it moves. Unlike Windows there is no
//! commit limit to consult; the hard verdict is exactly "available memory
//! less what this compile is expected to take falls under the floor"
//! (`LARP_MEMORY_FLOOR_MB`, default 1024; `0` turns the check off).
//!
//! When the free memory is enough for one more compile but not for a second,
//! the verdict is [`Verdict::Throttle`]: compiles go one at a time rather
//! than alongside each other, and none is refused for that alone.
//!
//! This is also the one pressure predicate of the run ([`pressured`]): host
//! RAM available under the 8 GiB reserve the unified budget keeps for the
//! rest of the system (`crate::host::KEEP_FREE_HOST`) means the title has begun
//! to eat that reserve, and optional work is trimmed (`crate::host::sweep`,
//! `crate::residency`). That makes external pressure visible, which the
//! startup-snapshot budget alone could not (known issue 5).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const PHYSICAL_FLOOR_MB: u64 = 1024;

/// What the system says is free.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Figures {
    /// The PC's physical memory.
    #[allow(dead_code)]
    pub(crate) physical: u64,
    /// Physical memory available now (host `MemAvailable`, less any cgroup
    /// limit that is closer).
    pub(crate) free_physical: u64,
}

/// What must remain free after a compile starts (0: not checked).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Floors {
    pub(crate) physical: u64,
}

/// The answer for one compile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allow,
    /// There is room for one compile but not for another alongside it:
    /// nothing is refused for that alone, compiles go one at a time.
    Throttle,
    /// Even one compile would leave less than the floor: put it off.
    Refuse,
}

impl Verdict {
    /// Whether the compile is turned down.
    pub(crate) fn refuses(self) -> bool {
        self == Verdict::Refuse
    }

    fn text(self) -> &'static str {
        match self {
            Verdict::Allow => "allowed",
            Verdict::Throttle => "room for one compile at a time only",
            Verdict::Refuse => "the memory left would fall under the floor",
        }
    }
}

/// The floor the switch names; a value that is not a number is the default.
pub(crate) fn floors_of(physical_mb: Option<&str>) -> Floors {
    let mb = |v: Option<&str>, default: u64| {
        v.and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(default)
            .saturating_mul(1 << 20)
    };
    Floors {
        physical: mb(physical_mb, PHYSICAL_FLOOR_MB),
    }
}

/// Whether `running` compiles plus one more can start. `expected` is what one
/// compile is expected to take (`crate::compilemem`). Unknown figures (the
/// call failed) let it through: nothing is known to be wrong.
pub(crate) fn decide(
    running: usize,
    expected: u64,
    figures: Option<Figures>,
    floors: Floors,
) -> Verdict {
    let Some(f) = figures else {
        return Verdict::Allow;
    };
    if floors.physical == 0 {
        return Verdict::Allow;
    }
    let wanted = (running as u64).saturating_add(1).saturating_mul(expected);
    let left = f.free_physical.saturating_sub(wanted);
    if left < floors.physical {
        return Verdict::Refuse;
    }
    if left < floors.physical.saturating_add(expected) {
        return Verdict::Throttle;
    }
    Verdict::Allow
}

/// A cgroup v2 limit, if one is closer than the host's free memory. Best
/// effort: wine maps the host filesystem as `Z:`, and a machine (or
/// container) without a limit reads `max` and says nothing.
fn cgroup_free() -> Option<u64> {
    let max = std::fs::read_to_string("Z:\\sys\\fs\\cgroup\\memory.max").ok()?;
    let max = max.trim();
    if max == "max" {
        return None;
    }
    let max: u64 = max.parse().ok()?;
    let current: u64 = std::fs::read_to_string("Z:\\sys\\fs\\cgroup\\memory.current")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(max.saturating_sub(current))
}

/// The system's figures now.
pub(crate) fn figures_now() -> Option<Figures> {
    let physical = crate::host::total_physical_ram()?;
    let host = crate::host::available_physical_ram()?;
    let free_physical = cgroup_free().map_or(host, |cg| host.min(cg));
    Some(Figures {
        physical,
        free_physical,
    })
}

/// The floor of this run.
pub(crate) fn floors() -> Floors {
    static FLOORS: OnceLock<Floors> = OnceLock::new();
    *FLOORS.get_or_init(|| {
        let floors = floors_of(std::env::var("LARP_MEMORY_FLOOR_MB").ok().as_deref());
        tracing::info!(
            floor_mb = floors.physical >> 20,
            "memory guard: a driver compile starts only while the free memory it would leave stays over the floor; under it, compiles go one at a time (LARP_MEMORY_FLOOR_MB; 0 turns the check off)"
        );
        floors
    })
}

/// Compiles refused (put off), since the start.
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// A compile the gate (`crate::compilemem`) did not let start: counted, said
/// in the log (the first, and every power of two after), and told to the
/// pipeline's maker, which queues the pipeline again later.
pub(crate) fn refuse_compile(what: &str, verdict: Verdict, figures: Option<Figures>) {
    let n = REFUSED.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_power_of_two() {
        tracing::warn!(
            what,
            so_far = n,
            free_physical_mb = figures.map_or(0, |f| f.free_physical >> 20),
            reason = verdict.text(),
            "memory guard: a compile is put off (it is queued again later; the process goes on)"
        );
    }
}

/// Whether `LARP_PRESSURE_TRIM` is on (unset or anything but `0`: on).
fn pressure_trim_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_PRESSURE_TRIM").is_none_or(|v| v != "0"))
}

static PRESSURED: AtomicBool = AtomicBool::new(false);

/// Whether the host's free RAM is under the reserve the unified budget keeps
/// for the rest of the system: external pressure the startup snapshot does
/// not show. Set once a second by [`refresh_pressure`] (`crate::host::sweep`).
pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed)
}

/// Samples the pressure predicate and logs each transition with its figures.
/// Returns whether the machine is pressured now. With `LARP_PRESSURE_TRIM=0`
/// nothing is sampled and nothing is ever pressured.
pub(crate) fn refresh_pressure() -> bool {
    if !pressure_trim_on() {
        return false;
    }
    let Some(available) = crate::host::available_physical_ram() else {
        return pressured();
    };
    let now = available < crate::host::KEEP_FREE_HOST;
    let was = PRESSURED.swap(now, Ordering::Relaxed);
    if now != was {
        if now {
            tracing::warn!(
                available_mib = available >> 20,
                reserve_mib = crate::host::KEEP_FREE_HOST >> 20,
                frame = crate::frame::current(),
                "memory pressure: host RAM available is under the reserve kept for the system; idle caches are let go and optional texture work waits until it clears (LARP_PRESSURE_TRIM, on unless =0)"
            );
        } else {
            tracing::info!(
                available_mib = available >> 20,
                frame = crate::frame::current(),
                "memory pressure cleared"
            );
        }
    }
    now
}

#[cfg(test)]
mod tests {
    use super::{Figures, Floors, Verdict, decide, floors_of};

    const GB: u64 = 1 << 30;

    fn figures(free_physical: u64) -> Option<Figures> {
        Some(Figures {
            physical: 31 * GB,
            free_physical,
        })
    }

    fn floors() -> Floors {
        floors_of(None)
    }

    #[test]
    fn the_default_floor_is_one_gb() {
        assert_eq!(floors(), Floors { physical: GB });
        assert_eq!(floors_of(Some(" 1024 ")), floors());
        assert_eq!(floors_of(Some("0")), Floors { physical: 0 });
        assert_eq!(
            floors_of(Some("many")),
            floors(),
            "what is not a number is the default"
        );
    }

    #[test]
    fn plenty_of_room_lets_a_compile_through() {
        // One compile of 1 GiB leaves 19 GiB: room for another too.
        assert_eq!(decide(0, GB, figures(20 * GB), floors()), Verdict::Allow);
        // Two running: 3 GiB expected, 17 GiB left.
        assert_eq!(decide(2, GB, figures(20 * GB), floors()), Verdict::Allow);
    }

    #[test]
    fn room_for_one_compile_throttles_and_refuses_nothing() {
        // 1 GiB expected, floor 1 GiB, 2 GiB free: after this one 1 GiB is
        // left (the floor), but not the second GiB that another would need.
        assert_eq!(decide(0, GB, figures(2 * GB), floors()), Verdict::Throttle);
        assert!(!Verdict::Throttle.refuses());
        assert_eq!(
            decide(0, GB, figures(2 * GB - 1), floors()),
            Verdict::Refuse
        );
    }

    #[test]
    fn the_cost_of_the_running_ones_is_taken_off_the_free_memory() {
        // 8 GiB free, 1 GiB each, floor 1 GiB.
        assert_eq!(decide(5, GB, figures(8 * GB), floors()), Verdict::Allow);
        assert_eq!(decide(6, GB, figures(8 * GB), floors()), Verdict::Throttle);
        assert_eq!(decide(7, GB, figures(8 * GB), floors()), Verdict::Refuse);
        // A bigger compile costs more: the same figures refuse sooner.
        assert_eq!(
            decide(2, 3 * GB, figures(8 * GB), floors()),
            Verdict::Refuse
        );
    }

    #[test]
    fn a_floor_of_zero_is_not_checked_and_unknown_figures_let_it_through() {
        let off = floors_of(Some("0"));
        assert_eq!(decide(40, GB, figures(0), off), Verdict::Allow);
        assert_eq!(decide(40, GB, None, floors()), Verdict::Allow);
    }

    #[test]
    fn a_compile_refused_for_memory_is_counted() {
        let before = super::REFUSED.load(std::sync::atomic::Ordering::Relaxed);
        super::refuse_compile("a test", Verdict::Refuse, figures(GB));
        let after = super::REFUSED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before);
    }
}
