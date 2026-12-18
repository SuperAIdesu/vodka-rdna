use super::*;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;

/// Local compatibility helper: hardware ray-tracing force-visible policy.
fn hwrt_requested() -> bool {
    false
}

const BOUND: u64 = 1;
const REAL: u64 = 1 << 1;
const BUSY: u64 = 1 << 2;
const HELD: u64 = 1 << 3;
const EAGER: u64 = 1 << 4;
const SEEN: u64 = 1 << 5;
const POOL: u32 = 8;
const POOLS: usize = 1 << 16;
const INDEX: u32 = 24;

static TABLE: [AtomicU64; PAGES] = [const { AtomicU64::new(0) }; PAGES];
static CELLS: [AtomicU64; SPACE.1 / CELL / 64] = [const { AtomicU64::new(0) }; SPACE.1 / CELL / 64];
static WINDOWS: [AtomicUsize; POOLS] = [const { AtomicUsize::new(0) }; POOLS];
static SIZES: [AtomicU64; POOLS] = [const { AtomicU64::new(0) }; POOLS];
static WARMED: [AtomicU64; POOLS] = [const { AtomicU64::new(0) }; POOLS];
static WARMING: RwLock<()> = RwLock::new(());
static ACTIVE: AtomicBool = AtomicBool::new(false);
static WANT: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static ONWARD: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];

const BINDS: usize = 0;
const UNBINDS: usize = 1;
const BY_TITLE: usize = 2;
const BY_US: usize = 3;
const FOR_KERNEL: usize = 4;
const READ: usize = 5;
const WRITTEN: usize = 6;
const REFUSED: usize = 7;
const NOW_BOUND: usize = 8;
const NOW_REAL: usize = 9;
const NOT_MADE: usize = 10;
const WARM: usize = 11;
const AHEAD: usize = 12;
const NOW_SEEN: usize = 13;
const SEEN_AT_ONCE: usize = 14;
const NOT_SEEN: usize = 15;
const SEEN_LATER: usize = 16;
const NOT_REVEALED: usize = 17;
// The VirtualProtect/VirtualFree outcomes of bind/unbind/make: the
// questions are whether the calls land at all (Wine's books say what?) and
// how many there are when a scene changes. Said in the periodic line.
const PROT_OK: usize = 18;
const PROT_FAILED: usize = 19;
const FREE_OK: usize = 20;
const FREE_FAILED: usize = 21;
const COMMITS: usize = 22;
const PROT_PAGES: usize = 23;
const SKIPPED_RW: usize = 24;
const FREE_PAGES: usize = 25;
static COUNTS: [AtomicU64; 26] = [const { AtomicU64::new(0) }; 26];

const SITES: usize = 64;
static SITE: [AtomicUsize; SITES] = [const { AtomicUsize::new(0) }; SITES];
static SITE_HITS: [AtomicU64; SITES] = [const { AtomicU64::new(0) }; SITES];

fn count(what: usize, n: u64) {
    COUNTS[what].fetch_add(n, Ordering::Relaxed);
}

fn uncount(what: usize) {
    COUNTS[what].fetch_sub(1, Ordering::Relaxed);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Plain,
    Hole,
    Pending,
    Real,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Piece {
    Plain,
    Through(usize),
    Hole,
}

pub(super) fn probe(um: &Um) -> bool {
    const MARK: u64 = 0x6c61_7a79_7061_6765;
    if !crate::safecopy::on() {
        tracing::info!("lazy pages: off, copies of title memory go through the kernel");
        return false;
    }
    let at = unsafe {
        mem::VirtualAlloc(
            std::ptr::null(),
            K64,
            mem::MEM_RESERVE | mem::MEM_COMMIT,
            mem::PAGE_READWRITE,
        )
    };
    if at.is_null() {
        return false;
    }
    unsafe { at.cast::<u64>().write_volatile(MARK) };
    let mut seen = 0u64;
    let kept = um.show_as(um.anchor, 0, K64, at as usize, 0)
        && unsafe { crate::safecopy::copy((&raw mut seen).cast(), at.cast(), 8) }
        && seen == MARK;
    um.hide(at as usize, K64);
    unsafe { mem::VirtualFree(at, 0, mem::MEM_RELEASE) };
    if kept {
        tracing::info!(
            "lazy pages: a mapping of the title's is a line in a table; its address is mapped when the title touches it"
        );
    } else {
        tracing::warn!(
            "lazy pages: off, the driver maps title addresses for the processor whatever it is asked"
        );
    }
    kept
}

fn wanted(page: usize) -> bool {
    WANT[page / 64].load(Ordering::Acquire) & 1 << (page % 64) != 0
}

/// Whether binding pages over `[at, at + len)` would produce a
/// card-visible alias right now — any of them wanted, or HW-RT showing
/// everything. Wanted bits are never cleared, so a page the card has
/// seen stays covered even after its old view is gone. Used to skip
/// the drain paired with a map apply: without a card-visible bind the
/// apply changes nothing on the card, so it cannot overtake pending
/// submissions; unmaps are left alone by the driver (`keep`, below).
pub(crate) fn any_wanted(at: usize, len: usize) -> bool {
    if hwrt_requested() {
        return true;
    }
    if at >= SPACE.1 || len == 0 {
        return false;
    }
    let (first, last) = (at >> 16, (at.saturating_add(len).min(SPACE.1) - 1) >> 16);
    for word in first / 64..=last / 64 {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if WANT[word].load(Ordering::Relaxed) & mask != 0 {
            return true;
        }
    }
    false
}

fn reveal(page: usize) {
    let seen = TABLE[page].load(Ordering::Acquire);
    if seen & BUSY == 0 && seen & (BOUND | EAGER | SEEN) != BOUND {
        return;
    }
    let entry = lock(page);
    if entry & (BOUND | EAGER | SEEN) != BOUND {
        unlock(page, entry);
        return;
    }
    let shown = get().is_some_and(|um| um.reveal(page << 16, K64));
    unlock(page, if shown { entry | SEEN } else { entry });
    if shown {
        count(SEEN_LATER, 1);
        count(NOW_SEEN, 1);
    } else if COUNTS[NOT_REVEALED].fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::warn!(
            at = format_args!("{:#x}", page << 16),
            "lazy pages: a page the card is to read could not be shown to it"
        );
    }
}

pub(crate) fn want(at: usize, len: usize) {
    if len == 0 || at >= SPACE.1 {
        return;
    }
    let (first, last) = (at >> 16, (at.saturating_add(len).min(SPACE.1) - 1) >> 16);
    for word in first / 64..=last / 64 {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if WANT[word].load(Ordering::Relaxed) & mask == mask {
            continue;
        }
        let mut new = mask & !WANT[word].fetch_or(mask, Ordering::AcqRel);
        while new != 0 {
            reveal(word * 64 + new.trailing_zeros() as usize);
            new &= new - 1;
        }
    }
}

pub(crate) fn want_onward(at: usize) {
    if at >= SPACE.1 {
        return;
    }
    let (word, bit) = ((at >> 16) / 64, 1u64 << ((at >> 16) % 64));
    if ONWARD[word].load(Ordering::Relaxed) & bit != 0 {
        return;
    }
    let end = (super::reach(at as u64) as usize).min(at.saturating_add(1 << 30));
    want(at, end.saturating_sub(at).max(CELL - at % CELL));
    ONWARD[word].fetch_or(bit, Ordering::Release);
}

fn marked(at: usize) -> bool {
    let cell = at / CELL;
    CELLS[cell / 64].load(Ordering::Relaxed) & 1 << (cell % 64) != 0
}

fn mark(at: usize, len: usize) {
    for cell in at / CELL..(at + len).div_ceil(CELL) {
        let bit = 1 << (cell % 64);
        if CELLS[cell / 64].load(Ordering::Relaxed) & bit == 0 {
            CELLS[cell / 64].fetch_or(bit, Ordering::Release);
        }
    }
    ACTIVE.store(true, Ordering::Release);
}

fn lock(page: usize) -> u64 {
    let mut spins = 0u32;
    loop {
        let entry = TABLE[page].fetch_or(BUSY, Ordering::AcqRel);
        if entry & BUSY == 0 {
            return entry;
        }
        spins += 1;
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
}

fn unlock(page: usize, entry: u64) {
    TABLE[page].store(entry & !BUSY, Ordering::Release);
}

fn kind(entry: u64) -> Kind {
    if entry & EAGER != 0 {
        Kind::Plain
    } else if entry & BOUND != 0 {
        if entry & REAL != 0 {
            Kind::Real
        } else {
            Kind::Pending
        }
    } else if entry & HELD != 0 {
        Kind::Hole
    } else {
        Kind::Plain
    }
}

fn through(entry: u64, at: usize) -> Option<usize> {
    if entry & (BOUND | EAGER) != BOUND {
        return None;
    }
    let window = WINDOWS[(entry >> POOL) as usize & (POOLS - 1)].load(Ordering::Acquire);
    (window != 0).then(|| window + (entry >> INDEX) as usize * K64 + (at & (K64 - 1)))
}

fn entry(at: usize) -> u64 {
    if at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return 0;
    }
    TABLE[at >> 16].load(Ordering::Acquire)
}

pub fn state(at: usize) -> Kind {
    kind(entry(at))
}

pub(crate) fn pending(at: usize) -> bool {
    state(at) == Kind::Pending
}

pub(crate) fn touches(at: usize, len: usize) -> bool {
    if !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 || len == 0 {
        return false;
    }
    let end = at.saturating_add(len).min(SPACE.1);
    (at / CELL..end.div_ceil(CELL))
        .any(|cell| CELLS[cell / 64].load(Ordering::Relaxed) & 1 << (cell % 64) != 0)
}

pub(crate) fn run(at: usize, most: usize) -> (Piece, usize) {
    if most == 0 || at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return (Piece::Plain, most);
    }
    let last = at.saturating_add(most).min(SPACE.1);
    if !marked(at) {
        let mut end = (at / CELL + 1) * CELL;
        while end < last && !marked(end) {
            end += CELL;
        }
        return (
            Piece::Plain,
            if end >= SPACE.1 {
                most
            } else {
                most.min(end - at)
            },
        );
    }
    let first = TABLE[at >> 16].load(Ordering::Acquire);
    let mut end = (at | (K64 - 1)) + 1;
    let next = |end: usize| TABLE[end >> 16].load(Ordering::Acquire);
    let piece = match (kind(first), through(first, at)) {
        (Kind::Pending | Kind::Real, Some(window)) => {
            while end < last && through(next(end), end) == Some(window + (end - at)) {
                end += K64;
            }
            Piece::Through(window)
        }
        (Kind::Hole, _) => {
            while end < last && kind(next(end)) == Kind::Hole {
                end += K64;
            }
            Piece::Hole
        }
        _ => {
            while end < last && marked(end) && {
                let e = next(end);
                kind(e) != Kind::Hole && through(e, end).is_none()
            } {
                end += K64;
            }
            Piece::Plain
        }
    };
    (piece, most.min(end - at))
}

pub fn linear(at: usize, len: usize) -> Option<usize> {
    match run(at, len) {
        (Piece::Through(window), n) if n == len && len != 0 => Some(window),
        _ => None,
    }
}

pub(crate) fn there(at: usize, len: usize) -> Option<bool> {
    if !touches(at, len) {
        return None;
    }
    let mut done = 0;
    while done < len {
        match run(at + done, len - done) {
            (Piece::Through(_), n) => done += n,
            (Piece::Hole, _) => return Some(false),
            (Piece::Plain, _) => return None,
        }
    }
    Some(true)
}

pub(crate) fn contiguous(at: usize, most: usize) -> usize {
    match run(at, most) {
        (Piece::Through(_), n) => n,
        _ => 0,
    }
}

pub(crate) fn touched_ahead(pages: u64) {
    count(AHEAD, pages);
}

pub fn bound(at: usize, len: usize) -> bool {
    there(at, len) == Some(true)
}

pub fn bound_run(at: usize, most: usize) -> usize {
    match run(at, most) {
        (Piece::Through(_), n) => {
            let mut done = n;
            while done < most {
                match run(at + done, most - done) {
                    (Piece::Through(_), n) => done += n,
                    _ => break,
                }
            }
            done
        }
        _ => 0,
    }
}

pub fn put(at: usize, data: &[u8]) -> bool {
    data.is_empty() || unsafe { crate::safecopy::copy(at as *mut u8, data.as_ptr(), data.len()) }
}

pub(crate) fn read_through(n: usize) {
    count(READ, n as u64);
}

pub(crate) fn wrote_through(n: usize) {
    count(WRITTEN, n as u64);
}

pub(crate) fn refused() {
    count(REFUSED, 1);
}

fn aligned(at: usize, len: usize) -> bool {
    (at | len) & (K64 - 1) == 0 && len != 0 && inside(at, len)
}

pub fn reserved(at: usize, len: usize) {
    if !aligned(at, len) {
        return;
    }
    mark(at, len);
    for page in at >> 16..(at + len) >> 16 {
        TABLE[page].fetch_or(HELD, Ordering::AcqRel);
    }
}

pub(super) fn released(at: usize, len: usize) {
    if !ACTIVE.load(Ordering::Relaxed) || !aligned(at, len) || !touches(at, len) {
        return;
    }
    let mut left = 0u64;
    for page in at >> 16..(at + len) >> 16 {
        if TABLE[page].load(Ordering::Acquire) & BOUND != 0 {
            left += 1;
            unbind(page << 16, K64);
        }
        TABLE[page].fetch_and(BUSY, Ordering::AcqRel);
        WANT[page / 64].fetch_and(!(1 << (page % 64)), Ordering::AcqRel);
        ONWARD[page / 64].fetch_and(!(1 << (page % 64)), Ordering::AcqRel);
    }
    if left != 0 {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            len,
            pages = left,
            "lazy pages: a reservation freed with pages still mapped in it; they were unmapped"
        );
    }
}

pub fn eager(at: usize, len: usize, set: bool) {
    if !ACTIVE.load(Ordering::Relaxed) || len == 0 || !inside(at, len) || !touches(at, len) {
        return;
    }
    for page in at >> 16..(at + len).div_ceil(K64) {
        let entry = TABLE[page].load(Ordering::Acquire);
        if set && entry & HELD != 0 && entry & EAGER == 0 {
            TABLE[page].fetch_or(EAGER, Ordering::AcqRel);
        } else if !set && entry & EAGER != 0 {
            TABLE[page].fetch_and(!EAGER, Ordering::AcqRel);
        }
    }
}

/// Sets [at, at+len) read-write for the title, one call per region of
/// Wine's books. Wine refuses a protection that crosses from one region
/// (one allocation) into another — a group-wide call was tried before and
/// tripped the title's startup assert — so each call is sub-ranged to the
/// region `VirtualQuery` reports, and a run already read-write is left
/// alone. Where a region call is still refused, the pages fall back to one
/// call each, as it always was. (`VICTORY_PROTECT_RUNS=0` is the old
/// behaviour, a call a page.)
fn protect(at: usize, len: usize) {
    if std::env::var_os("VICTORY_PROTECT_RUNS").is_some_and(|v| v == "0") {
        let mut old = 0;
        let mut page = at;
        while page < at + len {
            let done = unsafe {
                mem::VirtualProtect(page as *const c_void, K64, mem::PAGE_READWRITE, &mut old)
            } != 0;
            count(if done { PROT_OK } else { PROT_FAILED }, 1);
            if done {
                count(PROT_PAGES, 1);
            }
            page += K64;
        }
        return;
    }
    let end = at + len;
    let mut at = at;
    let mut old = 0;
    while at < end {
        let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let told = unsafe { mem::VirtualQuery(at as *const c_void, &mut info, size_of_val(&info)) };
        // What Wine's books hold over a bound group, said for the first
        // calls of a run: the shape of the regions decides what batching
        // can do (a call is refused across regions).
        static SAID: AtomicU64 = AtomicU64::new(0);
        if told != 0 && SAID.fetch_add(1, Ordering::Relaxed) < 16 {
            tracing::info!(
                at = format_args!("{at:#x}"),
                len,
                state = info.State,
                protect = info.Protect,
                type_ = info.Type,
                region = info.RegionSize,
                "lazy pages: a bound group's first region, as Wine holds it"
            );
        }
        let stop = if told != 0 {
            (info.BaseAddress as usize + info.RegionSize).clamp(at + 1, end)
        } else {
            end
        };
        let done =
            if told != 0 && info.State == mem::MEM_COMMIT && info.Protect == mem::PAGE_READWRITE {
                // Already read-write: setting it again is a syscall a page for
                // nothing (most of a scene change's pages, once warm).
                count(SKIPPED_RW, ((stop - at) / K64) as u64);
                true
            } else {
                let done = unsafe {
                    mem::VirtualProtect(
                        at as *const c_void,
                        stop - at,
                        mem::PAGE_READWRITE,
                        &mut old,
                    )
                } != 0;
                count(if done { PROT_OK } else { PROT_FAILED }, 1);
                if done {
                    count(PROT_PAGES, ((stop - at) / K64) as u64);
                }
                done
            };
        if !done {
            // A page a call, as before: whatever the region call could not
            // take, the page call might (or refused, counted as such).
            let mut page = at;
            while page < stop {
                let done = unsafe {
                    mem::VirtualProtect(page as *const c_void, K64, mem::PAGE_READWRITE, &mut old)
                } != 0;
                count(if done { PROT_OK } else { PROT_FAILED }, 1);
                if done {
                    count(PROT_PAGES, 1);
                }
                page += K64;
            }
        }
        at = stop;
    }
}

pub fn bind(id: u32, offset: u64, len: usize, at: usize) -> Option<bool> {
    if !aligned(at, len) || offset as usize & (K64 - 1) != 0 || id as usize >= POOLS {
        return None;
    }
    let first = at >> 16;
    let was: Vec<u64> = (first..first + (len >> 16)).map(lock).collect();
    if was.iter().any(|e| e & EAGER != 0) {
        for (k, &e) in was.iter().enumerate() {
            unlock(first + k, e);
        }
        return None;
    }
    mark(at, len);
    let kind = |k: usize| (was[k] & (BOUND | REAL) == BOUND | REAL, wanted(first + k));
    let mut ok = true;
    let mut k = 0;
    while k < was.len() {
        let (touched, seen) = kind(k);
        let n = (k..was.len())
            .take_while(|&i| kind(i) == (touched, seen))
            .count();
        let (base, from) = (at + k * K64, offset + (k * K64) as u64);
        let protection = if touched { READ_WRITE } else { 0 }
            | if seen || hwrt_requested() { 0 } else { HIDDEN };
        let shown = super::map(id, from, n * K64, base, protection);
        if shown {
            count(if seen { SEEN_AT_ONCE } else { NOT_SEEN }, n as u64);
        }
        if !shown {
            super::unalias(base, n * K64);
        }
        if touched && shown {
            // One call per region of Wine's books, not one a page (a scene
            // change sets thousands). A region run already read-write is
            // left alone.
            protect(base, n * K64);
        }
        for i in 0..n {
            let e = was[k + i];
            let page_at = base + i * K64;
            if touched && !shown {
                let done = unsafe {
                    mem::VirtualFree(
                        page_at as *mut c_void,
                        K64,
                        mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
                    )
                } != 0;
                count(if done { FREE_OK } else { FREE_FAILED }, 1);
            }
            if e & (BOUND | SEEN) == BOUND | SEEN {
                uncount(NOW_SEEN);
            }
            let now = if shown {
                if e & BOUND == 0 {
                    count(NOW_BOUND, 1);
                }
                if seen {
                    count(NOW_SEEN, 1);
                }
                e & (HELD | REAL)
                    | BOUND
                    | if seen { SEEN } else { 0 }
                    | (id as u64) << POOL
                    | ((from >> 16) + i as u64) << INDEX
            } else {
                if e & BOUND != 0 {
                    uncount(NOW_BOUND);
                }
                if touched {
                    uncount(NOW_REAL);
                }
                e & HELD
            };
            unlock(first + k + i, now);
        }
        ok &= shown;
        k += n;
    }
    count(BINDS, was.len() as u64);
    Some(ok)
}

/// What Wine holds over [at, at+len): the first region that is not plain
/// reserved placeholder, if there is one (its address, state, protection,
/// type and region size) — for the runs that replace placeholder whole.
fn not_reserved(at: usize, len: usize) -> Option<(usize, u32, u32, u32, usize)> {
    let end = at + len;
    let mut at = at;
    while at < end {
        let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let told = unsafe { mem::VirtualQuery(at as *const c_void, &mut info, size_of_val(&info)) };
        if told == 0 {
            return Some((at, 0, 0, 0, 0));
        }
        if info.State != mem::MEM_RESERVE {
            return Some((at, info.State, info.Protect, info.Type, info.RegionSize));
        }
        at = info.BaseAddress as usize + info.RegionSize;
    }
    None
}

/// Says the first times a run was refused for the state of the pages, so
/// the divergence between our table and Wine's books can be seen. A cap
/// each for the made runs and the free runs, so one cannot hide the other.
fn refused_run(what: &str, found: (usize, u32, u32, u32, usize)) {
    static SAID_MADE: AtomicU64 = AtomicU64::new(0);
    static SAID_FREE: AtomicU64 = AtomicU64::new(0);
    let said = match what {
        "a made run" => &SAID_MADE,
        _ => &SAID_FREE,
    };
    if said.fetch_add(1, Ordering::Relaxed) < 32 {
        tracing::warn!(
            what,
            at = format_args!("{:#x}", found.0),
            state = found.1,
            protect = found.2,
            kind = found.3,
            region = found.4,
            "lazy pages: a run refused, the pages are not reserved placeholder"
        );
    }
}

/// Gives [at, at+len) back to the placeholder it was carved from, one call
/// per region of Wine's books: a call across two regions is refused. Where
/// a region call is refused, the pages fall back to one call each, as it
/// always was.
fn give_back(at: usize, len: usize) -> bool {
    let end = at + len;
    let mut at = at;
    let mut ok = true;
    while at < end {
        let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let told = unsafe { mem::VirtualQuery(at as *const c_void, &mut info, size_of_val(&info)) };
        let stop = if told != 0 {
            (info.BaseAddress as usize + info.RegionSize).clamp(at + 1, end)
        } else {
            end
        };
        if told != 0 && info.State != mem::MEM_COMMIT {
            // Not ours to free (a page our table calls real, Wine does
            // not): said, and left as it is — a later fault takes it
            // again through the retry that frees first.
            refused_run(
                "a free run",
                (at, info.State, info.Protect, info.Type, info.RegionSize),
            );
            at = stop;
            continue;
        }
        let done = unsafe {
            mem::VirtualFree(
                at as *mut c_void,
                stop - at,
                mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
            )
        } != 0;
        count(if done { FREE_OK } else { FREE_FAILED }, 1);
        if done {
            count(FREE_PAGES, (stop - at).div_ceil(K64) as u64);
        }
        if !done {
            // A page a call, as before: whatever the region call could not
            // take, the page call might (or refused, counted as such).
            let mut page = at;
            while page < stop {
                let done = unsafe {
                    mem::VirtualFree(
                        page as *mut c_void,
                        K64,
                        mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
                    )
                } != 0;
                count(if done { FREE_OK } else { FREE_FAILED }, 1);
                if done {
                    count(FREE_PAGES, 1);
                }
                ok &= done;
                page += K64;
            }
        } else {
            ok &= done;
        }
        at = stop;
    }
    ok
}

pub fn unbind(at: usize, len: usize) -> Option<bool> {
    if !aligned(at, len) {
        return None;
    }
    let first = at >> 16;
    let was: Vec<u64> = (first..first + (len >> 16)).map(lock).collect();
    if !was.iter().any(|e| e & BOUND != 0) {
        for (k, &e) in was.iter().enumerate() {
            unlock(first + k, e);
        }
        return None;
    }
    let mut ok = super::unalias(at, len);
    // The pages that were materialized are given back in runs, one call
    // per region of Wine's books, keeping whole what the faults made
    // whole: a call each split the runs into a page apiece, and every
    // fault after that paid for the splitting again. (VICTORY_FREE_RUNS=0
    // is the old behaviour, a call a page.)
    if std::env::var_os("VICTORY_FREE_RUNS").is_some_and(|v| v == "0") {
        for (k, &e) in was.iter().enumerate() {
            if e & (BOUND | REAL) == BOUND | REAL {
                let done = unsafe {
                    mem::VirtualFree(
                        (at + k * K64) as *mut c_void,
                        K64,
                        mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
                    )
                } != 0;
                count(if done { FREE_OK } else { FREE_FAILED }, 1);
                if done {
                    count(FREE_PAGES, 1);
                }
                ok &= done;
            }
        }
    } else {
        let mut k = 0;
        while k < was.len() {
            if was[k] & (BOUND | REAL) != BOUND | REAL {
                k += 1;
                continue;
            }
            let end = (k..was.len())
                .take_while(|&i| was[i] & (BOUND | REAL) == BOUND | REAL)
                .count()
                + k;
            ok &= give_back(at + k * K64, (end - k) * K64);
            k = end;
        }
    }
    for (k, &e) in was.iter().enumerate() {
        if e & BOUND != 0 {
            uncount(NOW_BOUND);
            count(UNBINDS, 1);
        }
        if e & (BOUND | SEEN) == BOUND | SEEN {
            uncount(NOW_SEEN);
        }
        if e & (BOUND | REAL) == BOUND | REAL {
            uncount(NOW_REAL);
        }
        unlock(first + k, e & (HELD | EAGER));
    }
    Some(ok)
}

fn reserve(base: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let commit = || unsafe {
        let at = mem::VirtualAlloc2(
            GetCurrentProcess(),
            base as *const c_void,
            len,
            mem::MEM_RESERVE | mem::MEM_COMMIT | mem::MEM_REPLACE_PLACEHOLDER,
            mem::PAGE_NOACCESS,
            std::ptr::null_mut(),
            0,
        ) as usize;
        count(COMMITS, 1);
        at == base
    };
    commit() || {
        unsafe {
            mem::VirtualFree(
                base as *mut c_void,
                len,
                mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
            )
        };
        commit()
    }
}

/// How many pages one fault makes real, at most: the pages after the one
/// faulted, each bound one page over in the same pool, still pending, and
/// shown to the card the same. A scene change touches them one after
/// another, each a fault, each with a commit, a driver mapping and a
/// protection of its own; the run takes those once for all of them.
/// `VICTORY_MADE_AT_ONCE=<n>` (unset: 256) — 1 is the old behaviour.
fn made_at_once() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_MADE_AT_ONCE")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(256)
    })
}

fn make(entry: u64, base: usize, pages: usize) -> bool {
    let Some(um) = get() else {
        return false;
    };
    let id = (entry >> POOL) as usize & (POOLS - 1);
    let memory = um
        .state()
        .pools
        .get(id)
        .and_then(|pool| pool.as_ref())
        .map(|pool| pool.memory);
    let Some(memory) = memory else {
        return false;
    };
    let len = pages * K64;
    if !reserve(base, len) {
        return false;
    }
    let protection = READ_WRITE
        | if entry & SEEN == 0 && !hwrt_requested() {
            HIDDEN
        } else {
            0
        };
    if !um.show_as(memory, (entry >> INDEX) * K64 as u64, len, base, protection) {
        unsafe {
            mem::VirtualFree(
                base as *mut c_void,
                len,
                mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
            )
        };
        return false;
    }
    let mut old = 0;
    let done =
        unsafe { mem::VirtualProtect(base as *const c_void, len, mem::PAGE_READWRITE, &mut old) };
    count(if done != 0 { PROT_OK } else { PROT_FAILED }, 1);
    if done == 0 {
        // Wine would not take the protection: the pages are given back
        // and the fault reported, so the single-page fallback (and its
        // own accounting) sees them as they were.
        unsafe {
            mem::VirtualFree(
                base as *mut c_void,
                len,
                mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER,
            )
        };
        return false;
    }
    count(PROT_PAGES, pages as u64);
    true
}

pub(crate) fn materialize(at: usize) -> bool {
    if at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return false;
    }
    let page = at >> 16;
    let entry = lock(page);
    if entry & (BOUND | EAGER) != BOUND {
        unlock(page, entry);
        return false;
    }
    if entry & REAL != 0 {
        unlock(page, entry);
        return true;
    }
    // The pages after this one that the same fault is best made for: each
    // bound one page over in the same pool, still pending, not eager, and
    // shown to the card the same. They are locked as they are taken, in
    // the one order every path locks pages in.
    let mut held: Vec<(usize, u64)> = Vec::new();
    while held.len() + 1 < made_at_once() {
        let next = page + held.len() + 1;
        if next >= PAGES {
            break;
        }
        let e = lock(next);
        let joins = e & (BOUND | EAGER | REAL) == BOUND
            && e & SEEN == entry & SEEN
            && (e >> POOL) & (POOLS - 1) as u64 == (entry >> POOL) & (POOLS - 1) as u64
            && (e >> INDEX) == (entry >> INDEX) + (held.len() + 1) as u64;
        if !joins {
            unlock(next, e);
            break;
        }
        held.push((next, e));
    }
    // The whole run at once; where the run is refused, the faulting page
    // alone, as it always was (the run's pages are left pending).
    let run = held.len() + 1;
    let whole = if run == 1 {
        make(entry, page << 16, 1)
    } else {
        match not_reserved(page << 16, run * K64) {
            None => make(entry, page << 16, run),
            Some(found) => {
                refused_run("a made run", found);
                false
            }
        }
    };
    let made = whole || (run > 1 && make(entry, page << 16, 1));
    unlock(page, if made { entry | REAL } else { entry });
    for (next, e) in held {
        unlock(next, if whole { e | REAL } else { e });
    }
    if made {
        count(NOW_REAL, if whole { run as u64 } else { 1 });
    } else if COUNTS[NOT_MADE].fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            error = %std::io::Error::last_os_error(),
            "lazy pages: a page the title touched could not be mapped at its address"
        );
    }
    made
}

pub(crate) fn each_pending(at: usize, len: usize, mut f: impl FnMut(usize)) {
    if !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 || len == 0 {
        return;
    }
    let end = at.saturating_add(len).min(SPACE.1);
    let mut page = at & !(K64 - 1);
    while page < end {
        if !marked(page) {
            page = (page / CELL + 1) * CELL;
            continue;
        }
        if kind(TABLE[page >> 16].load(Ordering::Acquire)) == Kind::Pending {
            f(page);
        }
        page += K64;
    }
}

pub(crate) fn for_kernel(n: u64) {
    count(FOR_KERNEL, n);
}

fn image() -> (usize, usize) {
    static RANGE: OnceLock<(usize, usize)> = OnceLock::new();
    *RANGE.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
        if base == 0 {
            return (0, 0);
        }
        let size = unsafe {
            let header = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
            ((header + 0x50) as *const u32).read_unaligned() as usize
        };
        (base, base + size)
    })
}

pub(crate) fn touched(rip: usize) {
    let (base, end) = image();
    let ours = (base..end).contains(&rip);
    count(if ours { BY_US } else { BY_TITLE }, 1);
    if rip == 0 {
        return;
    }
    let key = if ours { rip - base } else { rip | 1 << 63 };
    for probe in 0..SITES {
        let slot = ((key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) + probe) % SITES;
        let held = SITE[slot]
            .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
            .unwrap_or_else(|held| held);
        if held == 0 || held == key {
            SITE_HITS[slot].fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

pub(super) fn pool_opened(id: usize, window: usize, bytes: u64) {
    if id < POOLS {
        SIZES[id].store(bytes, Ordering::Release);
        WINDOWS[id].store(window, Ordering::Release);
    }
}

pub(super) struct Closed(#[allow(dead_code)] Option<std::sync::RwLockWriteGuard<'static, ()>>);

pub(super) fn pool_closing(id: usize) -> Closed {
    if id >= POOLS {
        return Closed(None);
    }
    WINDOWS[id].store(0, Ordering::Release);
    SIZES[id].store(0, Ordering::Release);
    if WARMED[id].swap(0, Ordering::AcqRel) == 0 {
        return Closed(None);
    }
    Closed(Some(WARMING.write().unwrap_or_else(|e| e.into_inner())))
}

pub fn warm_pool(id: u32) {
    const STEP: usize = 256;
    static TURN: AtomicU64 = AtomicU64::new(1);
    let id = id as usize;
    if id >= POOLS {
        return;
    }
    let (window, bytes) = (
        WINDOWS[id].load(Ordering::Acquire),
        SIZES[id].load(Ordering::Acquire) as usize,
    );
    if window == 0 || bytes == 0 {
        return;
    }
    let turn = TURN.fetch_add(1, Ordering::Relaxed);
    WARMED[id].store(turn, Ordering::Release);
    let spawned = std::thread::Builder::new()
        .name("pool warm".into())
        .spawn(move || {
            use windows_sys::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            };
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
            let started = std::time::Instant::now();
            let mut at = 0;
            while at < bytes {
                let warming = WARMING.read().unwrap_or_else(|e| e.into_inner());
                if WARMED[id].load(Ordering::Acquire) != turn {
                    return;
                }
                let end = (at + STEP * K64).min(bytes);
                while at < end {
                    unsafe { ((window + at) as *const u8).read_volatile() };
                    at += K64;
                }
                drop(warming);
            }
            count(WARM, (bytes >> 20) as u64);
            tracing::info!(
                id,
                mb = bytes >> 20,
                ms = started.elapsed().as_millis() as u64,
                "lazy pages: a pool's window touched whole, ahead of its first use"
            );
        });
    if spawned.is_err() {
        WARMED[id].store(0, Ordering::Release);
    }
}

pub(super) fn line() -> Option<String> {
    use std::fmt::Write;
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let n: Vec<u64> = COUNTS.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    let mut sites: Vec<(u64, usize)> = SITE
        .iter()
        .zip(&SITE_HITS)
        .map(|(site, hits)| (hits.load(Ordering::Relaxed), site.load(Ordering::Relaxed)))
        .filter(|&(hits, site)| hits != 0 && site != 0)
        .collect();
    sites.sort_unstable_by(|a, b| b.cmp(a));
    let mut from = String::new();
    for (hits, site) in sites.into_iter().take(12) {
        if site >> 63 != 0 {
            let _ = write!(from, " title {:#x}={hits}", site & !(1 << 63));
        } else {
            let _ = write!(from, " exe+{site:#x}={hits}");
        }
    }
    let card = format!(
        "; {} of the mapped shown to the card, since the start {} at once, {} not, {} of those when first read",
        n[NOW_SEEN], n[SEEN_AT_ONCE], n[NOT_SEEN], n[SEEN_LATER]
    );
    Some(format!(
        "lazy pages: {} mapped in the table, {} of them at the title's address{card}; since the start {} mappings and {} unmappings, {} pages touched by the title, {} by us, {} beside those, {} for the kernel ({} failed); {} MiB read and {} MiB written through pool windows, {} copies stopped at an unmapped page; {} MiB of windows touched ahead; protections: {} calls for {} pages, {} refused, {} pages already read-write; frees: {} calls for {} pages, {} refused, {} commit attempts on touch; touched from:{from}",
        n[NOW_BOUND],
        n[NOW_REAL],
        n[BINDS],
        n[UNBINDS],
        n[BY_TITLE],
        n[BY_US],
        n[AHEAD],
        n[FOR_KERNEL],
        n[NOT_MADE],
        n[READ] >> 20,
        n[WRITTEN] >> 20,
        n[REFUSED],
        n[WARM],
        n[PROT_OK],
        n[PROT_PAGES],
        n[PROT_FAILED],
        n[SKIPPED_RW],
        n[FREE_OK],
        n[FREE_PAGES],
        n[FREE_FAILED],
        n[COMMITS]
    ))
}
