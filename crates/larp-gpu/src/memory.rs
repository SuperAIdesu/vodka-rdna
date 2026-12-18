//! Title memory by address, for translated shaders that read and write
//! through raw 40-bit addresses (`larp_shader::emit::SLOT_MEMORY`: the
//! title's programs that walk the console's ray-tracing structures, the
//! only ones whose translations do; the structures lie in plain title
//! memory, in no buffer object, and nothing builds them).
//!
//! The copies are the ones every other access uses ([`crate::shadow`]: a
//! title buffer's copy, or the 4 MiB window of memory outside buffers), so
//! a root view and a raw address reach the same host bytes. This module
//! keeps what a shader needs to find them:
//!
//! - the **directory**: per 64 KiB page of title address space the number
//!   of the copy that holds the page (0: none) and the page's byte offset
//!   in it; one buffer for all lists, entries only ever go from empty to
//!   filled;
//! - per view heap a run of slots with a raw unordered access view of each
//!   numbered copy (slot 0 of the run: a null view, for pages without a
//!   copy);
//! - the **faults**: the page numbers shaders found empty, read back here
//!   once a frame, so the copies exist from the next frame on. A pointer a
//!   shader takes out of memory cannot be known before it runs; the
//!   addresses a dispatch is given as root views are made ready before it.
//!
//! **A page that is not there when a shader touches it is a lost access**:
//! the read gives 0, the store is dropped, and the fault note only helps
//! the next frame. So before a dispatch the host makes ready everything it
//! can see the dispatch name: the whole copy around each root view, around
//! each pair of root constants that is a title address and around each
//! root constant that is one in 256-byte units, and the 4 MiB after each
//! (a structure may cross a window's end).
//!
//! shortcut: a copy that is numbered is kept until nothing named it for
//! [`IDLE_FRAMES`] frames, and there are at most [`COPIES`] of them (4 MiB
//! windows mostly: 4 GiB at most). Every list of such a shader brings up
//! to date the numbered copies something named in the last [`IDLE_FRAMES`]
//! frames and, if it can store by address, declares them written (the
//! bytes are compared on the CPU afterwards, as for any unordered access
//! view): a dirty-page mask written by the shader would bound both.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use larp_shader::emit::{MEMORY_FAULTS, MEMORY_PAGES};
use windows::Win32::Graphics::Direct3D12::*;

use crate::askwhy::{Ask, Who};
use crate::descriptor::host::HostHeap;
use crate::host::{HostList, host};
use crate::shadow::Shadow;

/// Copies that can be numbered (the run of heap slots is one longer).
/// The top numbers are reserved for in-place stretches of title memory.
const COPIES: u32 = (1 << 12) - 1;
/// A window of memory outside buffers (`shadow.rs`).
const CELL: u64 = 4 << 20;
/// A directory page.
const PAGE: u64 = 1 << 16;
/// A buffer of pieces (`crate::pieces`) is numbered in sections of this
/// size (a large one is one section): a raw view reaches 2^27 dwords at
/// most, and a directory offset is 32 bits.
const SECTION: u64 = crate::pieces::LARGE;
/// A stretch of title memory reached in place, and how many there may be.
/// The first stretch starts at the lowest address unified memory shows
/// ([`crate::um::CELL`]); later ones align to [`STRETCH`].
const STRETCH: u64 = 128 << 20;
const STRETCHES: usize = 1 << 10;
const STRETCH_TOP: usize = COPIES as usize - 1 - card::LIMIT;
/// Pages of a 4 MiB cell (the unit unified memory shows in place).
const CELL_PAGES: u64 = crate::um::CELL as u64 / PAGE;
/// One arena's page, as a directory offset (kept for the packed walker).
const PACKED_LIMIT: u64 = 64 << 20;
/// Frames over which every packed structure is looked at again.
const SWEEP: usize = 128;
/// A packed structure not named for so many frames is looked at anyway.
const AGAIN: u64 = 8;

/// Local minimal card-page limiter: the target crate has no card-merge
/// shader/submission hook yet, so no card pages are reserved. Keeping the
/// limit named makes the number layout match xmem's in-place stretches.
mod card {
    pub(super) const LIMIT: usize = 0;
}

/// A page moved in place, for the directory.
fn within(page: u64) -> u64 {
    let at = page * PAGE;
    if at < STRETCH {
        at - crate::um::CELL as u64
    } else {
        at % STRETCH
    }
}

fn stretched(n: usize) -> bool {
    n <= STRETCH_TOP && n + STRETCHES > STRETCH_TOP
}

/// Whether title memory is reached in place (default on; `LARP_BVH_IN_PLACE`
/// or `VICTORY_BVH_IN_PLACE` set to `0`/`off`/`false`/`no` disables).
pub(crate) fn in_place() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let mut set = false;
        for key in ["VICTORY_BVH_IN_PLACE", "LARP_BVH_IN_PLACE"] {
            if let Ok(value) = std::env::var(key) {
                set = true;
                let v = value.trim().to_ascii_lowercase();
                if !matches!(v.as_str(), "0" | "off" | "false" | "no") {
                    return true;
                }
            }
        }
        !set
    })
}

/// Bookkeeping for `whole` / `let_go`: title memory the title committed
/// whole (shown in place from the start), and ranges it let go. Kept in a
/// small pure state so the transitions can be tested without a GPU.
struct InPlaceBook {
    whole: Vec<(u64, u64)>,
    let_go: Vec<(u64, u64)>,
    whole_pending: bool,
    let_go_pending: bool,
    /// Whether any page was put in place (a `let_go` matters only then).
    placed: bool,
}

impl InPlaceBook {
    const fn new() -> Self {
        Self {
            whole: Vec::new(),
            let_go: Vec::new(),
            whole_pending: false,
            let_go_pending: false,
            placed: false,
        }
    }

    fn whole(&mut self, at: u64, len: u64, enabled: bool) {
        if len == 0 || !enabled {
            return;
        }
        self.whole.push((at, len));
        self.whole_pending = true;
    }

    fn let_go(&mut self, at: u64, len: u64) {
        if len == 0 || !self.placed {
            return;
        }
        self.whole.retain(|&(start, _)| start != at);
        self.let_go.push((at, len));
        self.let_go_pending = true;
    }

    fn mark_placed(&mut self) {
        self.placed = true;
    }

    fn take_whole(&mut self) -> Option<Vec<(u64, u64)>> {
        if !self.whole_pending {
            return None;
        }
        self.whole_pending = false;
        Some(std::mem::take(&mut self.whole))
    }

    fn take_let_go(&mut self) -> Option<Vec<(u64, u64)>> {
        if !self.let_go_pending {
            return None;
        }
        self.let_go_pending = false;
        Some(std::mem::take(&mut self.let_go))
    }

    fn requeue_whole(&mut self, later: Vec<(u64, u64)>) {
        if later.is_empty() {
            return;
        }
        self.whole.extend(later);
        self.whole_pending = true;
    }
}

static IN_PLACE_BOOK: Mutex<InPlaceBook> = Mutex::new(InPlaceBook::new());

fn in_place_book() -> std::sync::MutexGuard<'static, InPlaceBook> {
    IN_PLACE_BOOK.lock().unwrap_or_else(|e| e.into_inner())
}

fn mark_placed() {
    in_place_book().mark_placed();
}

/// Title memory the title committed whole and the driver shows at once
/// (`um::alias`): in place it is reached by address from the first shader
/// on. A page first reached through its fault is a lost access, and what
/// the structure builder stores in one stays lost.
pub(crate) fn whole(at: usize, len: usize) {
    in_place_book().whole(at as u64, len as u64, in_place());
}

/// Title memory `[at, at + len)` is about to show something else or be
/// freed (`um::span_gone`): any in-place entries showing it are dropped.
pub(crate) fn let_go(at: usize, len: usize) {
    in_place_book().let_go(at as u64, len as u64);
}

/// A packed ("dehydrated") structure the builder came to.
struct Packed {
    frame: u64,
    len: u64,
    header: u64,
}

/// The bytes of a packed structure whose first two dwords these are: the
/// version (6) with the marks of a bottom level and of one that is packed,
/// and its size unpacked in 64-byte nodes.
fn packed_len(header: u64) -> Option<u64> {
    let (version, nodes) = (header as u32, header >> 32);
    let marks = version >> 16;
    let len = (nodes + 1) * 64;
    (version & 0xFFFF == 6 && marks & 0x8100 == 0x8100 && nodes > 0 && len <= PACKED_LIMIT).then_some(len)
}

/// Puts what `title` holds into `ours` (what was last taken): the dwords
/// that differ. How many.
#[cfg_attr(not(test), allow(dead_code))]
fn merge(title: &[u8; 4096], ours: &mut [u8], never: bool) -> usize {
    if never {
        ours.copy_from_slice(title);
        return title.len() / 4;
    }
    if ours == title {
        return 0;
    }
    let mut changed = 0;
    for (t, o) in title.chunks_exact(4).zip(ours.chunks_exact_mut(4)) {
        if t != o {
            o.copy_from_slice(t);
            changed += 1;
        }
    }
    changed
}

struct Memory {
    /// Buffer, its mapping, its GPU address.
    directory: (ID3D12Resource, *mut u32, u64),
    /// What the CPU wrote to the directory, two dwords a page: read here,
    /// not through the mapping (shaders never write the directory, and a
    /// directory in the card's memory is slow to read from the CPU).
    entries: Vec<u32>,
    faults: (ID3D12Resource, *mut u32, u64),
    /// Copy `n` is `copies[n - 1]`; None: a number given back
    /// ([`Memory::give_back`]), free for the next copy.
    copies: Vec<Option<Numbered>>,
    /// Numbered copies by their `Arc` (its address while numbered) and
    /// section ([`Numbered::section`]; `u64::MAX` for a whole copy).
    by_shadow: HashMap<(usize, u64), u32>,
    /// Numbers given back, free.
    free: Vec<u32>,
    /// Numbers handed out so far: each hand-out's id (`Numbered::id`).
    handed: u64,
    /// Per host view heap (by address): the first slot of its run, the
    /// hand-out whose view each slot shows (0: the null view), and
    /// `handed` when the run was last brought up to date.
    heaps: HashMap<usize, HeapRun>,
    /// The frame the faults were last read in.
    frame: u64,
    /// The frame now, for `Numbered::used`.
    now: u64,
    /// Pages asked for this frame that are not the title's memory.
    refused: std::collections::HashSet<u64>,
    /// In-place stretches: number (near [`STRETCH_TOP`]), mirror buffer,
    /// offset in that buffer.
    stretches: Vec<(usize, ID3D12Resource, u64)>,
    stretch_made: Vec<bool>,
    /// Pages currently shown in place.
    placed: u64,
    /// Packed structures the builder came to.
    packed: HashMap<u64, Packed>,
    packed_order: Vec<u64>,
    packed_sweep: usize,
}

/// A numbered copy.
struct Numbered {
    shadow: Arc<Shadow>,
    /// Which hand-out of its number this is (unique over the run).
    id: u64,
    /// The last frame something named one of its pages (a root view, a
    /// constant, a fault).
    used: std::cell::Cell<u64>,
    /// The directory pages that show it.
    pages: Vec<u32>,
    /// Of a buffer of pieces: the section numbered, as its offset in the
    /// copy and its bytes; the directory's offsets and the
    /// raw view are the section's.
    section: Option<(u64, u64)>,
}

impl Numbered {
    /// The title memory the number stands for: the copy's, or its section's.
    fn span(&self) -> (u64, u64) {
        let (start, len) = self.shadow.span();
        self.section.map_or((start, len), |(at, n)| (start + at, n))
    }

    fn key(&self) -> (usize, u64) {
        (Arc::as_ptr(&self.shadow) as usize, self.section.map_or(u64::MAX, |s| s.0))
    }
}

struct HeapRun {
    base: u32,
    shown: Vec<u64>,
    handed: u64,
    stretches_shown: usize,
}

/// A number is given back only if nothing named its copy for this many
/// frames: lists recorded since have run by then, and none of those after
/// reaches the copy through the directory (they find the page empty, note
/// a fault, and it gets a number again).
const IDLE_FRAMES: u64 = 8;

/// Per frame: numbers given back, pages left without a copy for want of a
/// number (diagnostics).
static GIVEN_BACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static NO_NUMBER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Per frame, what the lists of shaders that read title memory by address
/// asked of the refreshes ([`ready`]): lists that looked over the numbered
/// copies, then copies and bytes brought up to date, and left out as idle.
static WHOLE: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];
const W_LISTS: usize = 0;
const W_REFRESHED: usize = 1;
const W_IDLE: usize = 3;

// SAFETY: the mappings are of buffers the struct owns; all access is under
// the mutex.
unsafe impl Send for Memory {}

static MEMORY: Mutex<Option<Memory>> = Mutex::new(None);

/// What a draw binds.
pub(crate) struct Ready {
    pub(crate) directory: u64,
    pub(crate) faults: u64,
    /// The view heap slot of the null view; copy `n`'s view is `n` further.
    pub(crate) base: u32,
}

impl Memory {
    fn new() -> Option<Memory> {
        let host = host()?;
        let make = |dwords: u64, what: &str| {
            let (buffer, data) = host.shared_buffer(crate::hostmem::Pool::Bind, dwords * 4)?;
            crate::host::name(&buffer, || format!("title memory by address: {what}"));
            // SAFETY: a fresh mapping of at least that many bytes.
            unsafe { std::ptr::write_bytes(data, 0, (dwords * 4) as usize) };
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            Some((buffer, data.cast::<u32>(), gpu))
        };
        tracing::debug!("title memory by address: a shader reads or writes through raw addresses");
        let dwords = u64::from(MEMORY_PAGES) * 2;
        // The directory is in the card's memory where the host can map it
        // there: every access of a shader that walks a structure reads it
        // first, and the next node's address waits for the read. In the
        // PC's memory each was a trip over the bus.
        let directory = match host.card_mapped_buffer(crate::hostmem::Pool::Bind, dwords * 4) {
            Some((buffer, data)) => {
                crate::host::name(&buffer, || "title memory by address: directory, in the card's memory".into());
                // SAFETY: a fresh mapping of that many bytes.
                unsafe { std::ptr::write_bytes(data, 0, (dwords * 4) as usize) };
                // SAFETY: a live buffer.
                let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                tracing::debug!("title memory by address: the directory is in the card's memory");
                (buffer, data.cast::<u32>(), gpu)
            }
            None => {
                tracing::debug!(
                    "title memory by address: the host maps no buffer in the card's memory; the directory is in the PC's"
                );
                make(dwords, "directory")?
            }
        };
        #[cfg(feature = "diagnostics")]
        DIRECTORY_ON_CARD.store(
            if crate::host::heap_kind(&directory.0).contains("PC memory") { 1 } else { 2 },
            std::sync::atomic::Ordering::Relaxed,
        );
        // The faults: in the PC's memory. Shaders store to them only for a
        // page that has no copy, and the host reads them once a frame (16
        // KiB; from the card's write-combined memory that is a read over the
        // bus).
        let fault_dwords = u64::from(MEMORY_FAULTS);
        let faults = make(fault_dwords, "faults")?;
        Some(Memory {
            directory,
            entries: vec![0; dwords as usize],
            faults,
            copies: Vec::new(),
            by_shadow: HashMap::new(),
            free: Vec::new(),
            handed: 0,
            heaps: HashMap::new(),
            frame: u64::MAX,
            now: crate::frame::current(),
            refused: Default::default(),
            stretches: Vec::new(),
            stretch_made: vec![false; STRETCHES],
            placed: 0,
            packed: HashMap::new(),
            packed_order: Vec::new(),
            packed_sweep: 0,
        })
    }

    /// The directory's entry of `page` as the low number (0: none), without
    /// masking: a stretch's number is near [`STRETCH_TOP`].
    fn copy_of(&self, page: u64) -> Option<u32> {
        if page >= u64::from(MEMORY_PAGES) {
            return None;
        }
        self.entry(page).0.checked_sub(1)
    }

    /// Gets or makes the mirror stretch `k` of title memory reached in
    /// place, and its number in the directory/view run.
    fn stretch(&mut self, k: usize) -> Option<usize> {
        if k >= STRETCHES {
            return None;
        }
        let n = STRETCH_TOP - k;
        if self.stretch_made[k] {
            return Some(n);
        }
        let start = (k as u64 * STRETCH).max(crate::um::CELL as u64);
        let (buffer, offset) = crate::um::mirror_over(start, STRETCH)?;
        crate::host::name(&buffer, || format!("title memory by address: stretch {k}"));
        self.stretches.push((n, buffer, offset));
        self.stretch_made[k] = true;
        Some(n)
    }

    /// Whether `page` can be reached directly in place: unified memory
    /// covers it, a mirror can be placed there, and it is not a piece of
    /// title buffer the copies already own.
    fn direct(&self, page: u64) -> bool {
        let at = page * PAGE;
        static LOW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let low = *LOW.get_or_init(|| {
            std::env::var_os("VICTORY_LOW_MEMORY").is_none_or(|v| v != "0")
        });
        (page >= 0x1_0000 || low)
            && page < u64::from(MEMORY_PAGES) - 1
            && crate::um::covers(at, PAGE)
            && crate::um::placeable(at, PAGE)
            && crate::texture::committed(at as *const u8, PAGE as usize)
            && !crate::pieces::holds(at, PAGE)
    }

    /// Puts `page` in place in a stretch of title memory itself, filling
    /// the rest of its 4 MiB cell too when it is direct. Whether it is in
    /// place after.
    fn put_in_place(&mut self, page: u64) -> bool {
        if let Some(n) = self.copy_of(page) {
            return stretched(n as usize);
        }
        if !self.direct(page) {
            return false;
        }
        let Some(n) = self.stretch((page * PAGE / STRETCH) as usize) else {
            return false;
        };
        let first = page / CELL_PAGES * CELL_PAGES;
        let mut placed = 0u64;
        for other in first..first + CELL_PAGES {
            if self.entry(other).0 == 0 && (other == page || self.direct(other)) {
                self.fill(other, n as u32 + 1, within(other) as u32);
                crate::um::lazy::want((other * PAGE) as usize, PAGE as usize);
                placed += 1;
            }
        }
        if placed != 0 {
            self.placed += placed;
            mark_placed();
        }
        true
    }

    /// [`Memory::put_in_place`] of every page of `[at, at + len)`; false if
    /// a stretch of it has no mirror yet.
    fn put_whole(&mut self, at: u64, len: u64) -> bool {
        let end = (at + len).div_ceil(PAGE).min(u64::from(MEMORY_PAGES) - 1);
        let mut placed = 0u64;
        for page in at / PAGE..end {
            if self.entry(page).0 != 0 || !self.direct(page) {
                continue;
            }
            let Some(n) = self.stretch((page * PAGE / STRETCH) as usize) else {
                return false;
            };
            self.fill(page, n as u32 + 1, within(page) as u32);
            placed += 1;
        }
        if placed != 0 {
            crate::um::lazy::want(at as usize, len as usize);
            self.placed += placed;
            mark_placed();
            tracing::info!(
                start = format_args!("{at:#x}"),
                mb = len >> 20,
                pages = placed,
                "title memory by address: memory the title committed whole is in place from the start"
            );
        }
        true
    }

    /// Drops in-place entries whose pages show title memory let go.
    fn let_go(&mut self, ranges: Vec<(u64, u64)>) {
        for (at, len) in ranges {
            let end = (at + len).div_ceil(PAGE).min(u64::from(MEMORY_PAGES) - 1);
            for page in at / PAGE..end {
                if self.copy_of(page).is_some_and(|n| stretched(n as usize)) {
                    self.empty(page);
                    self.placed = self.placed.saturating_sub(1);
                }
            }
        }
    }

    /// The bytes of a packed ("dehydrated") structure title memory has at
    /// `address` by now, and its first two dwords.
    fn packed_at(&self, address: u64) -> Option<(u64, u64)> {
        if address & 0xFF != 0 || !crate::texture::committed(address as *const u8, 8) {
            return None;
        }
        let mut header = [0u8; 8];
        crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
        let header = u64::from_le_bytes(header);
        Some((packed_len(header)?, header))
    }

    /// Whether the packed structure at `address` is still in title memory.
    fn there(&self, address: u64) -> bool {
        if !crate::texture::committed(address as *const u8, 8) {
            return false;
        }
        let mut header = [0u8; 8];
        crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
        self.packed.get(&address).is_some_and(|p| p.header == u64::from_le_bytes(header))
    }

    /// The packed structure at `address` is gone: forget it.
    fn gone(&mut self, address: u64) {
        if let Some(packed) = self.packed.remove(&address) {
            tracing::debug!(
                address = format_args!("{address:#x}"),
                len = packed.len,
                "title memory by address: a packed structure is gone"
            );
        }
    }

    /// Looks at some of the packed structures again.
    fn look_again(&mut self) {
        if self.packed_order.is_empty() {
            return;
        }
        for _ in 0..self.packed_order.len().div_ceil(SWEEP) {
            self.packed_sweep = (self.packed_sweep + 1) % self.packed_order.len();
            let address = self.packed_order[self.packed_sweep];
            if !self.packed.contains_key(&address) {
                self.packed_order.swap_remove(self.packed_sweep);
                if self.packed_order.is_empty() {
                    break;
                }
            } else if !self.there(address) {
                self.gone(address);
            }
        }
    }

    /// Maps every page of the packed structure at `address`.
    fn hold_packed(&mut self, address: u64, len: u64) {
        let last = (address + len - 1) / PAGE;
        for page in address / PAGE..=last {
            let _ = self.map(page * PAGE);
        }
    }

    /// At the submission of a list whose builder dispatch was given
    /// `address` outside buffers: title memory may have streamed the packed
    /// structure in after the list was recorded, so look again and map its
    /// pages. (Target lacks `Shadow::resend`, so the copy is refreshed by
    /// the next list; this keeps the structure/pages known meanwhile.)
    fn land(&mut self, address: u64) {
        let page = address / PAGE;
        if !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize) {
            return;
        }
        let Some((len, header)) = self.packed_at(address) else {
            return;
        };
        let frame = crate::frame::current();
        self.now = self.now.max(frame);
        if let Some(known) = self.packed.get_mut(&address) {
            let soon = known.frame + AGAIN >= frame;
            known.frame = frame;
            if known.header == header && soon {
                return;
            }
            if known.header != header {
                self.gone(address);
            }
        }
        let last = (address + len - 1) / PAGE;
        if !self.packed.contains_key(&address) {
            self.packed.insert(address, Packed { frame, len, header });
            self.packed_order.push(address);
            tracing::debug!(
                address = format_args!("{address:#x}"),
                len,
                "title memory by address: a packed structure came"
            );
        }
        for page in page..=last {
            let _ = self.map(page * PAGE);
        }
    }

    /// Gives the page of `address` its copy, if it has none and the memory
    /// is the title's; why not, if it has none after. A page that has one is
    /// noted used this frame.
    fn map(&mut self, address: u64) -> Result<(), &'static str> {
        let page = address / PAGE;
        // The last entry stays empty: addresses past the directory read it.
        if page >= u64::from(MEMORY_PAGES) - 1 {
            return Err("past the directory");
        }
        let n = self.entry(page).0;
        if n != 0 {
            if let Some(Some(c)) = self.copies.get(n as usize - 1) {
                c_used(c, self.now);
            }
            return Ok(());
        }
        if in_place() && self.put_in_place(page) {
            return Ok(());
        }
        let start = page * PAGE;
        // A shader's pointer, or a constant taken for an address, may be
        // anything: only memory the title has.
        if self.refused.contains(&page) {
            return Err("not the title's memory");
        }
        // A piece's address is no memory of the process's (`crate::pieces`).
        if !crate::pieces::holds(start, PAGE) && !crate::texture::committed(start as *const u8, PAGE as usize) {
            self.refused.insert(page);
            return Err("not the title's memory");
        }
        // The copy a root view at that address would get; a buffer that
        // ends inside the page is passed over for what holds all of it.
        let whole = |s: &Arc<Shadow>| s.offset_in(start).is_some_and(|_| s.left(start) >= PAGE);
        let Some(shadow) = crate::shadow::find(start, 1)
            .filter(whole)
            .or_else(|| crate::shadow::find(start, PAGE).filter(whole))
        else {
            return Err("no copy holds the page");
        };
        // SAFETY: a live buffer.
        let flags = unsafe { shadow.buffer.GetDesc() }.Flags;
        if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0 {
            return Err("its copy cannot be written by shaders");
        }
        // A buffer of pieces: the section around the page.
        let section = shadow.pieces_buffer().then(|| {
            let (first, len) = shadow.span();
            let at = (start - first) / SECTION * SECTION;
            (at, SECTION.min(len - at))
        });
        let key = (Arc::as_ptr(&shadow) as usize, section.map_or(u64::MAX, |s| s.0));
        let n = match self.by_shadow.get(&key) {
            Some(&n) => n as usize,
            None => {
                let Some(n) = self.number() else {
                    NO_NUMBER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| {
                        tracing::warn!(
                            COPIES,
                            "title memory by address: no number left for another copy (none given back: every \
                             numbered copy was named in the last frames); its pages read zeros"
                        )
                    });
                    return Err("no number left for another copy");
                };
                self.handed += 1;
                self.by_shadow.insert(key, n as u32);
                // Every page the copy holds whole, not only the one asked
                // for: a structure is more than 64 KiB.
                // shortcut: a page of a title buffer inside this one that
                // has a copy of its own is given this copy too.
                let mut pages = Vec::new();
                let (first, len) = {
                    let (first, len) = shadow.span();
                    section.map_or((first, len), |(at, n)| (first + at, n))
                };
                let mut at = first.next_multiple_of(PAGE);
                while at + PAGE <= first + len && at / PAGE < u64::from(MEMORY_PAGES) - 1 {
                    if self.entry(at / PAGE).0 == 0 {
                        self.fill(at / PAGE, n as u32 + 1, (at - first) as u32);
                        pages.push((at / PAGE) as u32);
                    }
                    at += PAGE;
                }
                self.copies[n] = Some(Numbered {
                    shadow: shadow.clone(),
                    id: self.handed,
                    used: std::cell::Cell::new(self.now),
                    pages,
                    section,
                });
                n
            }
        };
        let offset = shadow.offset_in(start).unwrap_or(0) - section.map_or(0, |s| s.0);
        if self.entry(page).0 == 0 {
            self.fill(page, n as u32 + 1, offset as u32);
            if let Some(Some(c)) = self.copies.get_mut(n) {
                c.pages.push(page as u32);
            }
        }
        if let Some(Some(c)) = self.copies.get(n) {
            c_used(c, self.now);
        }
        Ok(())
    }

    /// Directory entry `page` as the CPU wrote it: the copy's number (0:
    /// none), the page's byte offset in it.
    fn entry(&self, page: u64) -> (u32, u32) {
        let at = page as usize * 2;
        (self.entries[at], self.entries[at + 1])
    }

    /// Fills directory entry `page`: the offset first, then the number, so
    /// that a shader that sees the number sees the offset too (the fence
    /// keeps the order for a directory in the card's memory, whose mapping
    /// combines writes).
    fn fill(&mut self, page: u64, n: u32, offset: u32) {
        let at = page as usize * 2;
        self.entries[at + 1] = offset;
        self.entries[at] = n;
        // SAFETY: inside the directory's mapping.
        unsafe {
            let entry = self.directory.1.add(at);
            entry.add(1).write_volatile(offset);
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            entry.write_volatile(n);
        }
    }

    /// Empties directory entry `page`: the number first, so that a shader
    /// that sees no number reads no offset.
    fn empty(&mut self, page: u64) {
        let at = page as usize * 2;
        self.entries[at] = 0;
        self.entries[at + 1] = 0;
        // SAFETY: inside the directory's mapping.
        unsafe {
            let entry = self.directory.1.add(at);
            entry.write_volatile(0);
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            entry.add(1).write_volatile(0);
        }
    }

    /// A free number (index into `copies`, whose entry is then None): a
    /// new one while there are, else one given back, else the one whose
    /// copy was named longest ago, if that was [`IDLE_FRAMES`] or more ago.
    fn number(&mut self) -> Option<usize> {
        if let Some(n) = self.free.pop() {
            return Some(n as usize);
        }
        let most = if in_place() {
            STRETCH_TOP + 1 - STRETCHES
        } else {
            COPIES as usize
        };
        if self.copies.len() < most {
            self.copies.push(None);
            return Some(self.copies.len() - 1);
        }
        let n = self
            .copies
            .iter()
            .enumerate()
            .filter_map(|(n, c)| c.as_ref().map(|c| (n, c)))
            .filter(|(_, c)| c.used.get() + IDLE_FRAMES <= self.now)
            .min_by_key(|(_, c)| c.used.get())
            .map(|(n, _)| n)?;
        self.give_back(n);
        self.free.pop().map(|n| n as usize)
    }

    /// Takes number `n` (an index) from its copy: the directory pages that
    /// show it are emptied (a shader that reaches one notes a fault), the
    /// view heaps' slots show the next copy given the number when they are
    /// next brought up to date, and the copy is let go by its other holders
    /// in their time.
    fn give_back(&mut self, n: usize) {
        let Some(c) = self.copies.get_mut(n).and_then(Option::take) else {
            return;
        };
        for &page in &c.pages {
            if self.entry(u64::from(page)).0 == n as u32 + 1 {
                self.empty(u64::from(page));
            }
        }
        self.by_shadow.remove(&c.key());
        self.free.push(n as u32);
        GIVEN_BACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// The pages shaders found empty since the last frame: each gets its
    /// copy now.
    fn take_faults(&mut self) {
        let mut pages = Vec::new();
        for i in 1..MEMORY_FAULTS as usize {
            // SAFETY: inside the faults' mapping; the GPU may be writing, a
            // number missed now is written again next frame.
            let at = unsafe { self.faults.1.add(i) };
            // SAFETY: as above.
            let page = unsafe { at.read_volatile() };
            if page != 0 {
                pages.push(page);
                // SAFETY: as above.
                unsafe { at.write_volatile(0) };
            }
        }
        if !pages.is_empty() {
            // Each is an access that read 0 or was dropped.
            static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 50 {
                tracing::warn!(
                    pages = pages.len(),
                    first = format_args!("{:#x}", u64::from(pages[0]) * PAGE),
                    "title memory by address: shaders touched pages that had no copy (those accesses read 0 or were dropped); the copies are made now"
                );
            }
        }
        pages.sort_unstable();
        pages.dedup();
        for page in pages {
            let page = u64::from(page);
            if self.copy_of(page).is_some() {
                continue;
            }
            if in_place() && self.put_in_place(page) {
                continue;
            }
            let _ = self.map(page * PAGE);
        }
    }

    /// What a dispatch names: the copy around `address` and the 4 MiB
    /// after it.
    fn name(&mut self, address: u64) {
        let _ = self.map(address);
        let _ = self.map((address & !(CELL - 1)) + CELL);
    }
}

/// Notes copy `c` named in frame `now`.
fn c_used(c: &Numbered, now: u64) {
    c.used.set(c.used.get().max(now));
}

fn memory() -> std::sync::MutexGuard<'static, Option<Memory>> {
    MEMORY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Drops the per-heap run record when a title descriptor heap's `HostHeap`
/// is destroyed (`crate::descriptor::Heap::drop`). Rare enough that the
/// lock is fine even when `MEMORY` was never made.
pub(crate) fn forget_heap(host: &HostHeap) {
    let gone = memory()
        .as_mut()
        .and_then(|m| m.heaps.remove(&(std::ptr::from_ref(host) as usize)));
    drop(gone);
}

/// Where the directory is (diagnostics): 0 not made yet, 1 the PC's
/// memory, 2 the card's.
#[cfg(feature = "diagnostics")]
static DIRECTORY_ON_CARD: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether the directory of title memory by address is in the PC's memory
/// (diagnostics; `None` before it is made).
#[cfg(feature = "diagnostics")]
pub(crate) fn directory_in_pc() -> Option<bool> {
    match DIRECTORY_ON_CARD.load(std::sync::atomic::Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// What a program that reads title memory by address may reach, for the
/// timing run's report on the slowest programs (diagnostics): the heaps of
/// the directory and the fault notes, and the numbered copies by
/// placement (how many, MB), with those named this frame apart.
#[cfg(feature = "diagnostics")]
pub(crate) fn where_text() -> String {
    let guard = memory();
    let Some(m) = guard.as_ref() else {
        return "directory not made yet".into();
    };
    let mut by: Vec<(&'static str, u64, u64, u64, u64)> = Vec::new();
    for c in m.copies.iter().flatten() {
        let (_, len) = c.span();
        let now = c.used.get() == m.now;
        let place = c.shadow.placement();
        match by.iter_mut().find(|b| b.0 == place) {
            Some(b) => {
                b.1 += 1;
                b.2 += len;
                b.3 += u64::from(now);
                b.4 += if now { len } else { 0 };
            }
            None => by.push((place, 1, len, u64::from(now), if now { len } else { 0 })),
        }
    }
    let copies: Vec<String> = by
        .iter()
        .map(|(p, n, len, n_now, len_now)| {
            format!("{p} {n} ({:.1} MB; named this frame {n_now}, {:.1} MB)", *len as f64 / 1e6, *len_now as f64 / 1e6)
        })
        .collect();
    format!(
        "directory {}, fault notes {}, numbered copies by placement: {}",
        crate::host::heap_kind(&m.directory.0),
        crate::host::heap_kind(&m.faults.0),
        copies.join(", ")
    )
}

/// Copies numbered now, of them named in the last [`IDLE_FRAMES`] frames,
/// how many can be, and since the last call: numbers given back, pages
/// left without a copy for want of a number (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn numbered() -> (usize, usize, u32, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let (now, recent) = memory().as_ref().map_or((0, 0), |m| {
        let now = crate::frame::current();
        let live = m.copies.iter().flatten();
        (live.clone().count(), live.filter(|c| c.used.get() + IDLE_FRAMES > now).count())
    });
    (now, recent, COPIES, GIVEN_BACK.swap(0, Relaxed), NO_NUMBER.swap(0, Relaxed))
}

/// The report's line of title memory by address (diagnostics): the numbered copies and what
/// the lists of shaders that read it asked of the refreshes ([`WHOLE`]) since the last call.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    if memory().is_none() {
        return;
    }
    let (copies, recent, cap, given_back, no_number) = numbered();
    let w: [u64; 5] = std::array::from_fn(|i| WHOLE[i].swap(0, Relaxed));
    let per = |v: u64| v as f64 / frames;
    let mb = |v: u64| v as f64 / frames / (1 << 20) as f64;
    tracing::debug!(
        "  title memory by address: numbered copies {copies} of {cap}, {recent} of them named in the last \
         {IDLE_FRAMES} frames; per frame {:.1} numbers given back, {:.1} pages left without a copy for want of a \
         number, {:.1} lists looked over the numbered copies and brought {:.0} copies up to date ({:.1} MB), left \
         out {:.0} named by none in the last {IDLE_FRAMES} frames ({:.1} MB)",
        per(given_back),
        per(no_number),
        per(w[W_LISTS]),
        per(w[W_REFRESHED]),
        mb(w[W_REFRESHED + 1]),
        per(w[W_IDLE]),
        mb(w[W_IDLE + 1]),
    );
}

/// Before a draw whose shader reads title memory by address: what its
/// root arguments name gets its copies (`addresses`: its root views;
/// `constants`: its root constants, see the module), every numbered copy
/// has its view in `heap`'s run and is brought up to date when `list` is
/// submitted (and, with `writes`, copied back after). None if the host
/// cannot hold it; the draw is then dropped.
pub(crate) fn ready(
    list: &HostList,
    heap: &HostHeap,
    addresses: &[u64],
    constants: &[u32],
    writes: bool,
) -> Option<Ready> {
    let mut guard = memory();
    if guard.is_none() {
        *guard = Memory::new();
    }
    let m = guard.as_mut()?;
    let (let_go, whole) = {
        let mut book = in_place_book();
        (book.take_let_go(), book.take_whole())
    };
    if let Some(ranges) = let_go {
        m.let_go(ranges);
    }
    if let Some(ranges) = whole {
        let later: Vec<(u64, u64)> = ranges
            .into_iter()
            .filter(|&(at, len)| !m.put_whole(at, len))
            .collect();
        in_place_book().requeue_whole(later);
    }
    let frame = crate::frame::current();
    m.now = frame;
    if m.frame != frame {
        m.frame = frame;
        m.refused.clear();
        m.take_faults();
        m.look_again();
    }
    for &address in addresses {
        // A packed ("dehydrated") structure a build dispatch names: title
        // memory ships them packed and the builder unpacks them in place.
        // Map its pages now if its header is already there, and look again
        // at submission in case it streams in before the list runs.
        if writes && address >= 1 << 32 && list.first_use(usize::MAX - (7 << 33) - ((address >> 8) as usize & 0x3FFF_FFFF)) {
            if let Some((len, _)) = m.packed_at(address) {
                m.hold_packed(address, len);
            }
            list.defer_host(move || {
                if let Some(m) = MEMORY.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    m.land(address);
                }
            });
        }
        if writes && address >= 1 << 32 {
            let mut at = address;
            while at < address + (4 << 20) {
                let _ = m.map(at);
                at += PAGE;
            }
        } else {
            m.name(address);
        }
    }
    // A title address in two constants (low dword, then bits 32 to 39), or
    // in one in 256-byte units. A constant that only looks like one names
    // memory nothing reads; one that is not the title's memory is refused.
    for (i, &c) in constants.iter().enumerate() {
        if let Some(&high) = constants.get(i + 1)
            && (1..=0xFF).contains(&high)
            && c >= 0x1_0000
        {
            m.name(u64::from(c) | u64::from(high) << 32);
        }
        if c >= 0x0100_0000 {
            m.name(u64::from(c) << 8);
        }
    }
    let key = std::ptr::from_ref(heap) as usize;
    if !m.heaps.contains_key(&key) {
        // Held for the heap's life: not given back with a list's slots.
        let base = heap.dynamic(COPIES + 1)?;
        // Every slot of the run starts null: a number must never show a view
        // of another kind (copies, in-place stretches, unused).
        for n in 0..=COPIES {
            heap.null_raw_uav_at(base + n);
        }
        m.heaps.insert(
            key,
            HeapRun { base, shown: Vec::new(), handed: 0, stretches_shown: 0 },
        );
    }
    let (handed, copies, stretches) = (m.handed, &m.copies, &m.stretches);
    let run = m.heaps.get_mut(&key)?;
    if run.handed != handed {
        // Slots of numbers handed out (or given back) since: the copy that
        // has the number now, or the null view.
        run.shown.resize(copies.len(), 0);
        for (n, c) in copies.iter().enumerate() {
            let id = c.as_ref().map_or(0, |c| c.id);
            if run.shown[n] == id {
                continue;
            }
            match c {
                Some(c) => {
                    let (_, len) = c.span();
                    let at = c.section.map_or(0, |s| s.0);
                    heap.raw_uav_at(run.base + 1 + n as u32, &c.shadow.buffer, at, len);
                }
                None => heap.null_raw_uav_at(run.base + 1 + n as u32),
            }
            run.shown[n] = id;
        }
        run.handed = handed;
    }
    for (n, buffer, offset) in stretches.iter().skip(run.stretches_shown) {
        heap.raw_uav_at(run.base + 1 + *n as u32, buffer, *offset, STRETCH);
    }
    run.stretches_shown = stretches.len();
    let base = run.base;
    const READ: usize = usize::MAX - 0x6d;
    let first_read = list.first_use(READ);
    // Each copy once per list, whichever list numbered it. The title records
    // its lists on several threads, so a copy can be numbered by another list
    // (or by the frame's fault notes) after this list's first dispatch: this
    // list's shaders reach it through the directory all the same, and a copy
    // it has not brought up to date, or not declared written, would be read
    // as it stands and its stores never looked for. Keyed by hand-out (a
    // number given back and handed out again is another copy), and looked
    // over only when numbers were handed out since the list last looked.
    // Keys: bits 63 and 62 set, then the kind in bits 61..59, apart from
    // textures' and the others'.
    //
    // Not every numbered copy: not one nothing named in the last
    // [`IDLE_FRAMES`] frames (by a root view, a constant or a fault). Before,
    // every list with such a shader brought all of them up to date: the 1,023
    // copies of one run, over 4 GB a list, most of the 31 GB a frame asked of
    // the refreshes.
    // shortcut: a shader that reaches a page of an idle copy through a
    // pointer it read (no root view, no constant, no fault: the page has its
    // copy) reads it as it stands; the copy is brought up to date again once
    // something names it.
    let key = |kind: usize, value: u64| 3 << 62 | kind << 59 | (value as usize & ((1 << 59) - 1));
    let looks = [(0, 2, true), (1, 3, writes)];
    let now = m.now;
    for (epoch, each, wanted) in looks {
        if !wanted || !list.first_use(key(epoch, m.handed)) {
            continue;
        }
        let count = |w: usize, bytes: u64| {
            WHOLE[w].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            WHOLE[w + 1].fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
        };
        if each == 2 {
            WHOLE[W_LISTS].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        for c in m.copies.iter().flatten() {
            if !list.first_use(key(each, c.id)) {
                continue;
            }
            let (start, len) = c.span();
            if c.used.get() + IDLE_FRAMES <= now {
                if each == 2 {
                    count(W_IDLE, len);
                }
                continue;
            }
            if each == 2 {
                count(W_REFRESHED, len);
                c.shadow.refresh(list, start, len, Ask::sizeless(Who::RtWhole));
            } else if c.shadow.uploaded() {
                // A buffer object the title made for the CPU to write and the
                // GPU to read: that a program storing by address could reach
                // its copy through the directory is not a write of it
                // (counted).
                crate::bufobj::directory_declared();
            } else {
                c.shadow.gpu_writes(list, start, len);
            }
        }
    }
    if first_read {
        list.keep(&m.directory.0);
        list.keep(&m.faults.0);
    }
    Some(Ready { directory: m.directory.2, faults: m.faults.2, base })
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_piece_takes_what_changed() {
        let mut title = [7u8; 4096];
        let mut ours = vec![0u8; 4096];
        assert_eq!(merge(&title, &mut ours, true), 1024);
        assert_eq!(ours, title);
        assert_eq!(merge(&title, &mut ours, false), 0);
        title[41] = 8;
        assert_eq!(merge(&title, &mut ours, false), 1);
        assert_eq!(ours, title);
    }

    #[test]
    fn a_packed_structure_is_known_by_its_header() {
        let header = |version: u32, nodes: u32| u64::from(version) | u64::from(nodes) << 32;
        assert_eq!(packed_len(header(0x8102_0006, 0x9a1a)), Some(0x9a1b * 64));
        assert_eq!(packed_len(header(0x8002_0006, 0x9a1a)), None);
        assert_eq!(packed_len(header(0x0000_0006, 5)), None);
        assert_eq!(packed_len(header(0x8102_0007, 5)), None);
        assert_eq!(packed_len(header(0x8102_0006, 0)), None);
        assert_eq!(packed_len(header(0x8102_0006, 1 << 21)), None);
    }

    #[test]
    fn in_place_whole_and_let_go_are_bookkept() {
        let mut book = InPlaceBook::new();
        assert!(book.take_whole().is_none());
        assert!(book.take_let_go().is_none());

        // Whole ranges only matter in place and with bytes.
        book.whole(0x10_0000, PAGE, false);
        book.whole(0x10_0000, 0, true);
        assert!(!book.whole_pending);
        assert!(book.whole.is_empty());

        book.whole(0x10_0000, PAGE, true);
        book.whole(0x20_0000, PAGE, true);
        assert!(book.whole_pending);
        let taken = book.take_whole().unwrap();
        assert_eq!(taken, vec![(0x10_0000, PAGE), (0x20_0000, PAGE)]);
        assert!(!book.whole_pending);
        assert!(book.take_whole().is_none());

        // A failed placement keeps the range queued for the next list.
        book.requeue_whole(vec![(0x20_0000, PAGE)]);
        assert!(book.whole_pending);
        assert_eq!(book.take_whole().unwrap(), vec![(0x20_0000, PAGE)]);

        // Let-go ranges do nothing until something was placed in place.
        book.let_go(0x10_0000, PAGE);
        assert!(!book.let_go_pending);
        assert!(book.let_go.is_empty());

        book.mark_placed();
        book.whole(0x10_0000, PAGE, true);
        book.whole(0x30_0000, PAGE, true);
        let _ = book.take_whole();
        book.let_go(0x10_0000, PAGE);
        assert!(!book.whole.iter().any(|&(at, _)| at == 0x10_0000));
        assert!(book.whole.iter().any(|&(at, _)| at == 0x30_0000));
        assert!(book.let_go_pending);
        assert_eq!(book.take_let_go().unwrap(), vec![(0x10_0000, PAGE)]);
        assert!(!book.let_go_pending);
        assert!(book.take_let_go().is_none());
    }

    #[test]
    fn in_place_stretch_numbers_sit_below_copies() {
        // The top stretches are traced downward from STRETCH_TOP.
        assert!(stretched(STRETCH_TOP));
        assert!(stretched(STRETCH_TOP + 1 - STRETCHES));
        assert!(!stretched(STRETCH_TOP + 1));
        assert!(!stretched(STRETCH_TOP - STRETCHES));
        // Copies only grow into numbers below the stretches when in place.
        assert_eq!(STRETCH_TOP + 1 - STRETCHES, COPIES as usize - STRETCHES);
        // within() is relative to the mirror's start for both stretches.
        let first = crate::um::CELL as u64;
        assert_eq!(within(first / PAGE), 0);
        let later = (STRETCH / PAGE) + 3;
        assert_eq!(within(later), 3 * PAGE);
    }
}
