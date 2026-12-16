//! `xmem.dll`: console memory, served from host memory. The GPU side works
//! from CPU addresses (unified memory), so memory types and bandwidth
//! classes change nothing here; what constrains addresses (alignment,
//! 2 MiB pages, address-bit limits) is honoured.
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::{Layout, alloc, dealloc};
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use windows_sys::Win32::Foundation::{ERROR_COMMITMENT_LIMIT, HANDLE};
use windows_sys::Win32::System::Memory::{
    MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_DECOMMIT, MEM_EXTENDED_PARAMETER,
    MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE,
    MEM_RESERVE_PLACEHOLDER, MEMORY_BASIC_INFORMATION, MemExtendedParameterAddressRequirements,
    PAGE_NOACCESS, PAGE_READWRITE, ResetWriteWatch, VirtualAlloc, VirtualAlloc2, VirtualFree,
    VirtualProtect, VirtualQueryEx,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32GetPerformanceInfo, K32GetProcessMemoryInfo, PERFORMANCE_INFORMATION,
    PROCESS_MEMORY_COUNTERS,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::core::BOOL;

use crate::{HleModule, hle_export};

mod bind;

const MIB: usize = 1 << 20;

/// Standard memory the title has handed to the system.
static TRANSFERRED: AtomicUsize = AtomicUsize::new(0);

/// Early low-4GiB VA reservation held until the title's first `ADDRESS_32BIT`
/// allocation needs it (so warm-start driver/cache mappings cannot exhaust
/// the low 4 GiB before `grcDevice::InitClass` runs). Zero commit charge.
static LOW_GUARD: Mutex<Option<(usize, usize)>> = Mutex::new(None);

/// Reserves a contiguous VA guard region below 4 GiB (`MEM_RESERVE`,
/// `PAGE_NOACCESS`, zero commit charge) before D3D12 / drivers / shader caches
/// load. Released automatically if a 32-bit `XMemVirtualAlloc` request fails.
pub fn reserve_low_4gb() {
    let mut guard = LOW_GUARD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_some() {
        return;
    }
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: std::ptr::null_mut(),
        HighestEndingAddress: u32::MAX as *mut c_void,
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    for size in [512 * MIB, 256 * MIB, 128 * MIB, 64 * MIB] {
        // SAFETY: reserving an unmapped `PAGE_NOACCESS` VA range below 4 GiB;
        // `parameter` points at `requirements`, which outlives the call.
        let at = unsafe {
            VirtualAlloc2(
                GetCurrentProcess(),
                std::ptr::null(),
                size,
                MEM_RESERVE,
                PAGE_NOACCESS,
                &mut parameter,
                1,
            )
        };
        if !at.is_null() {
            *guard = Some((at as usize, size));
            tracing::info!(
                at = format_args!("{at:p}"),
                size_mb = size >> 20,
                "xmem: reserved low-4GiB virtual address guard for 32-bit title pools"
            );
            return;
        }
    }
    tracing::warn!(
        error = %std::io::Error::last_os_error(),
        "xmem: could not reserve low-4GiB virtual address guard"
    );
}

/// Releases the early low-4GiB VA guard if held; returns whether one was held.
pub fn release_low_4gb() -> bool {
    let held = LOW_GUARD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    let Some((at, size)) = held else {
        return false;
    };
    // SAFETY: `at` was reserved by `reserve_low_4gb` with `MEM_RESERVE`.
    let freed = unsafe { VirtualFree(at as *mut c_void, 0, MEM_RELEASE) };
    tracing::info!(
        at = format_args!("{:#x}", at),
        size_mb = size >> 20,
        freed = freed != 0,
        "xmem: released low-4GiB virtual address guard for 32-bit title allocation"
    );
    freed != 0
}

/// Calls and the time in them: calls, microseconds, the longest, and those
/// over a millisecond.
const CALLS: usize = 0;
const US: usize = 1;
const MOST_US: usize = 2;
const OVER_MS: usize = 3;

fn note_call(stats: &[AtomicU64; 4], us: u64) {
    stats[CALLS].fetch_add(1, Ordering::Relaxed);
    stats[US].fetch_add(us, Ordering::Relaxed);
    stats[MOST_US].fetch_max(us, Ordering::Relaxed);
    if us > 1_000 {
        stats[OVER_MS].fetch_add(1, Ordering::Relaxed);
    }
}

// Title-owned memory, for `XMemGetWorkingSetStatistics`: the title's own
// committed virtual memory and its physical page pools, nothing else. The
// layer's pools that back that virtual memory are the same bytes and are not
// added again; its copies, caches, wine/vkd3d and the rest of the process are
// not title memory at all. Reservations are address space, never DRAM, and so
// never count.

/// Committed bytes of title virtual memory (both `XMemAlloc` and the title's
/// `VirtualAlloc`). Read by the statistics export without a lock.
static TITLE_VIRTUAL: AtomicUsize = AtomicUsize::new(0);
/// Those commits by `[start, end)`, so a release takes back exactly what was
/// added even when the title commits, decommits and recommits parts of one
/// reservation. Only the writers take its lock; the export does not.
static TITLE_COMMITS: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());
/// Bytes of title physical pages (the 64 KiB page pools). One count per page:
/// extra views and aliases of the same page add nothing.
static TITLE_PHYSICAL: AtomicUsize = AtomicUsize::new(0);

/// The title's own memory in use, as the statistics export reports it.
fn title_used() -> usize {
    TITLE_VIRTUAL
        .load(Ordering::Relaxed)
        .saturating_add(TITLE_PHYSICAL.load(Ordering::Relaxed))
}

fn title_virtual_sub(len: usize) {
    let _ = TITLE_VIRTUAL.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
        Some(n.saturating_sub(len))
    });
}

/// A title commit whose free knows its length from the allocation's own
/// header (`XMemAlloc`'s host-heap blocks): no range is kept for it.
fn title_commit_sized(len: usize) {
    if len != 0 {
        TITLE_VIRTUAL.fetch_add(len, Ordering::Relaxed);
    }
}

fn title_uncommit_sized(len: usize) {
    title_virtual_sub(len);
}

/// A title commit whose total is not in the allocation (`VirtualAlloc`,
/// `XMemAlloc`'s unified blocks): its range is kept for the release.
fn title_commit(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let Some(end) = at.checked_add(len) else {
        return;
    };
    // Committing pages that already are (a recommit) adds only what is new.
    title_uncommit(at, end);
    TITLE_COMMITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(at, end);
    TITLE_VIRTUAL.fetch_add(len, Ordering::Relaxed);
}

/// Takes back title commits in `[start, end)`, splitting a commit that only
/// overlaps at one end.
fn title_uncommit(start: usize, end: usize) {
    if end <= start {
        return;
    }
    let mut removed = 0usize;
    {
        let mut commits = TITLE_COMMITS.lock().unwrap_or_else(|e| e.into_inner());
        let overlapping: Vec<(usize, usize)> = commits
            .range(..end)
            .filter_map(|(&at, &to)| (to > start).then_some((at, to)))
            .collect();
        for (at, to) in overlapping {
            commits.remove(&at);
            removed += to.min(end) - at.max(start);
            if at < start {
                commits.insert(at, start);
            }
            if to > end {
                commits.insert(end, to);
            }
        }
    }
    title_virtual_sub(removed);
}

/// The end of the allocation at `at`, from the host's books; `at` when it is
/// not (or no longer) an allocation base.
fn allocation_end(at: usize) -> usize {
    let mut cursor = at;
    let mut end = 0;
    loop {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: our own process and a valid out pointer.
        let n = unsafe {
            VirtualQueryEx(
                GetCurrentProcess(),
                cursor as *const c_void,
                &mut info,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if n == 0 || info.AllocationBase as usize != at {
            break;
        }
        let next = (info.BaseAddress as usize).saturating_add(info.RegionSize);
        if next <= cursor {
            break;
        }
        end = next;
        cursor = next;
    }
    end
}

/// Takes back every title commit in the allocation based at `at`.
fn title_release(at: usize) {
    let end = allocation_end(at);
    if end > at {
        title_uncommit(at, end);
        return;
    }
    // The allocation is already gone from the host's books: take back the
    // commit that starts there, if one does.
    let mut commits = TITLE_COMMITS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(to) = commits.remove(&at) {
        drop(commits);
        title_virtual_sub(to - at);
    }
}

fn title_physical_add(len: usize) {
    if len != 0 {
        TITLE_PHYSICAL.fetch_add(len, Ordering::Relaxed);
    }
}

fn title_physical_sub(len: usize) {
    let _ = TITLE_PHYSICAL.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
        Some(n.saturating_sub(len))
    });
}

// Console additions to the host's flags.
/// 2 MiB pages; the host reads this bit as large pages, which need a
/// privilege.
const PAGES_2M: u32 = 0x2000_0000;
/// With `PAGES_2M`: 64 KiB pages; the host reads it as AWE memory.
const PAGES_64K_BIT: u32 = 0x40_0000;
const PAGES_64K: u32 = PAGES_2M | PAGES_64K_BIT;
/// The host's protection constants and `PAGE_GUARD`. Above them the console
/// adds GPU access bits (0x800-0x40000). Write-combining and uncached are
/// dropped too: our GPU side reads this memory through the CPU.
const HOST_PROTECTION: u32 = 0x1ff;
/// The standard `winnt.h` `PAGE_GRAPHICS_*` bits in an XMem protection: the
/// GPU's access to the pages. Regions with a read-only GPU bit and no
/// writable one cannot be written by shaders on console hardware, so the GPU
/// side need not track, compare or copy back what shaders write there
/// (`VICTORY_GPU_RO_SKIP`). `PAGE_GRAPHICS_NOACCESS` is left out: titles pass
/// it on empty placeholder reservations.
const PAGE_GRAPHICS_NOACCESS: u32 = 0x0000_0800;
const PAGE_GRAPHICS_READONLY: u32 = 0x0000_1000;
const PAGE_GRAPHICS_READWRITE: u32 = 0x0000_2000;
const PAGE_GRAPHICS_EXECUTE: u32 = 0x0000_4000;
const PAGE_GRAPHICS_EXECUTE_READ: u32 = 0x0000_8000;
const PAGE_GRAPHICS_EXECUTE_READWRITE: u32 = 0x0001_0000;
const PAGE_GRAPHICS_RO_MASK: u32 =
    PAGE_GRAPHICS_READONLY | PAGE_GRAPHICS_EXECUTE | PAGE_GRAPHICS_EXECUTE_READ;
const PAGE_GRAPHICS_RW_MASK: u32 = PAGE_GRAPHICS_READWRITE | PAGE_GRAPHICS_EXECUTE_READWRITE;
/// The host's page, which title memory is cut on for the GPU side.
const HOST_PAGE: usize = 4096;

fn page_aligned_range(at: usize, size: usize) -> Option<(usize, usize)> {
    if at == 0 || size == 0 {
        return None;
    }
    let start = at & !(HOST_PAGE - 1);
    let end = at.checked_add(size)?.checked_next_multiple_of(HOST_PAGE)?;
    Some((start, end - start))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GpuProtection {
    /// Shaders cannot write the pages: no GPU write tracking is needed.
    ReadOnly,
    /// The pages may be written by shaders (or say nothing of the GPU).
    Clear,
    /// Only the placeholder's NOACCESS GPU bit: leave what was known as it
    /// is.
    Keep,
}

fn classify_gpu_protection(asked: u32) -> GpuProtection {
    if asked & PAGE_GRAPHICS_RO_MASK != 0 && asked & PAGE_GRAPHICS_RW_MASK == 0 {
        GpuProtection::ReadOnly
    } else if asked & PAGE_GRAPHICS_RW_MASK != 0
        || asked & (PAGE_GRAPHICS_NOACCESS | PAGE_GRAPHICS_RO_MASK) == 0
    {
        GpuProtection::Clear
    } else {
        GpuProtection::Keep
    }
}

/// Tells the GPU side what the console protection says of shader writes:
/// read-only pages are recorded, writable ones (and those with no GPU bit)
/// are forgotten, and the placeholder's NOACCESS alone keeps what was known.
fn note_gpu_protection(at: usize, size: usize, asked: u32) {
    let Some((at, size)) = page_aligned_range(at, size) else {
        return;
    };
    match classify_gpu_protection(asked) {
        GpuProtection::ReadOnly => larp_gpu::title_memory_gpu_readonly(at, size),
        GpuProtection::Clear => larp_gpu::title_memory_gpu_writable(at, size),
        GpuProtection::Keep => {}
    }
}

/// XMem flags of memory both processors reach: all of ours.
const GRAPHICS: u64 = 3;
/// XMem flag bit of 32-bit graphics memory.
const ADDRESS_32BIT: u64 = 4;
/// The host's write watching (not in windows-sys' memory module).
const MEM_WRITE_WATCH: u32 = 0x20_0000;

/// The addresses XMem `flags` allow, first and last: the low 4 GiB for
/// 32-bit memory; else from 4 GiB (kept for 32-bit requests, which the
/// title's big pools would otherwise crowd out) up to 46 down to 40 bits
/// from the field at bit 12, or 40 bits without one: the console keeps
/// title memory there, and its ray-tracing structures must be (
/// the title's BVH builder refuses one above; the title asks for its GPU heap
/// with no field). Decision 0001.
fn address_range(flags: u64) -> (usize, usize) {
    let space = Some(larp_gpu::um::SPACE);
    let bits = match (flags & ADDRESS_32BIT, flags >> 12 & 7) {
        (0, 0) => 40,
        (0, field) => 47 - field,
        _ => return (space.map_or(0, |s| s.0), u32::MAX as usize),
    };
    (
        1 << 32,
        ((1 << bits) - 1).min(space.map_or(usize::MAX, |s| s.1 - 1)),
    )
}

pub extern "system" fn XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    flags: u64,
    protect: u32,
) -> *mut c_void {
    let _zone = larp_tracy::zone!("title: XMemVirtualAlloc", "{size} B");
    let (asked_kind, asked_protect) = (kind, protect);
    let (lowest, highest) = address_range(flags);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: if kind & (PAGES_2M | PAGES_64K_BIT) == PAGES_2M {
            2 * MIB
        } else {
            0
        },
    };
    let asked = protect;
    let mut protect = match protect & HOST_PROTECTION {
        0 => PAGE_NOACCESS,
        p => p,
    };
    // A reservation of 64 KiB pages takes physical pages later
    // (`XMemMapPhysicalPages`); on the host only a placeholder can.
    // shortcut: committing part of such a reservation later would fail
    // (the title's 23 calls never do); replace that part of the
    // placeholder then.
    let placeholder = kind & PAGES_64K == PAGES_64K && kind & MEM_COMMIT == 0;
    if placeholder {
        if kind & MEM_REPLACE_PLACEHOLDER != 0 {
            // Part of a placeholder the title split: it stays one, but still
            // record the GPU protection bits (a split sub-region of a shared
            // buffer may be read-only where the whole is not).
            if !base.is_null() {
                note_gpu_protection(base as usize, size, asked);
            }
            larp_gpu::regions::reserved(base as usize, size, asked_kind, flags, asked_protect, true);
            return base;
        }
        protect = PAGE_NOACCESS;
    }
    let combined = asked & 0x400 != 0;
    let mut kind = kind & !(PAGES_2M | PAGES_64K_BIT);
    // The write-combined heap is committed as the title allocates from it
    // (`larp_gpu::wcdemand`), where its allocator's entries are hooked.
    let on_demand = base.is_null() && larp_gpu::wcdemand::on_demand(asked_kind, flags, asked_protect);
    if on_demand {
        kind &= !MEM_COMMIT;
    }
    if placeholder {
        kind |= MEM_RESERVE | MEM_RESERVE_PLACEHOLDER;
    }
    let backed = !placeholder
        && base.is_null()
        && kind & MEM_COMMIT != 0
        && kind & MEM_RESERVE_PLACEHOLDER == 0
        && protect == PAGE_READWRITE
        && size >= PAGE
        && size.is_multiple_of(4096);
    let reserved = kind & MEM_RESERVE_PLACEHOLDER != 0;
    let spanned = base.is_null() && (backed || reserved);
    let asked_size = size;
    let size = if spanned {
        size.next_multiple_of(larp_gpu::um::CELL)
    } else {
        size
    };
    if spanned {
        requirements.Alignment = larp_gpu::um::CELL;
    }
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // Address requirements apply to reservations at an address of our choice.
    let constrained = base.is_null();
    if constrained {
        kind |= MEM_RESERVE;
        // The GPU side copies only the pages the title wrote since its last
        // copy (`larp_gpu`, decision 0007); placeholders cannot be
        // watched (their physical-page views are copied whole).
        if kind & MEM_RESERVE_PLACEHOLDER == 0 {
            kind |= MEM_WRITE_WATCH;
        }
    }
    // SAFETY: the title's own arguments, cleaned of console bits; the
    // parameter points at `requirements`, which outlives the call.
    let mut at = unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            base,
            size,
            kind,
            protect,
            if constrained {
                &mut parameter
            } else {
                std::ptr::null_mut()
            },
            constrained.into(),
        )
    };
    // If a 32-bit-constrained reservation failed, release our early low-4GiB
    // guard and retry once before failing back to the title.
    if at.is_null() && constrained && flags & ADDRESS_32BIT != 0 && release_low_4gb() {
        // SAFETY: same validated arguments and live `parameter`/`requirements`.
        at = unsafe {
            VirtualAlloc2(
                GetCurrentProcess(),
                base,
                size,
                kind,
                protect,
                &mut parameter,
                1,
            )
        };
    }
    if at.is_null() {
        let error = std::io::Error::last_os_error();
        if kind & MEM_COMMIT != 0 {
            commit_refused(size, "virtual memory", error);
        } else {
            tracing::warn!(
                size,
                kind = format_args!("{kind:#x}"),
                flags = format_args!("{flags:#x}"),
                %error,
                "XMemVirtualAlloc refused"
            );
        }
    }
    if base.is_null() {
        tracing::debug!(
            size,
            kind = format_args!("{kind:#x}"),
            flags = format_args!("{flags:#x}"),
            at = format_args!("{at:p}"),
            "XMemVirtualAlloc"
        );
    }
    if !at.is_null() {
        larp_gpu::regions::reserved(at as usize, size, asked_kind, flags, asked_protect, !base.is_null());
        if on_demand {
            larp_gpu::wcdemand::reserved(at as usize, size, protect);
        }
    }
    if !at.is_null() && !placeholder {
        if kind & MEM_COMMIT != 0 {
            title_commit(at as usize, size);
        }
        larp_gpu::title_memory_allocated(at as usize, size);
    }
    if !at.is_null() && spanned {
        larp_gpu::um::span(at as usize, size);
        if reserved {
            larp_gpu::um::lazy::reserved(at as usize, size);
        }
    }
    if !at.is_null() && !base.is_null() && kind & MEM_COMMIT != 0 {
        larp_gpu::um::lazy::eager(at as usize, size, true);
    }
    if !at.is_null() && backed {
        back(at as usize, asked_size.next_multiple_of(4096), combined);
    }
    let size = asked_size;
    // (the tested title asks for its 32-bit heap with kind 0x42000,
    // without the 64 KiB page bits: not `placeholder` above, though the host
    // makes a placeholder of it all the same.)
    if !at.is_null() && constrained && kind & MEM_COMMIT == 0 && flags & ADDRESS_32BIT != 0 {
        LOW_RESERVATIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((at as usize, size));
    }
    note_protection(asked, kind, flags, at as usize, size);
    if !at.is_null() {
        // A new reservation's pages start writable until a protection says
        // otherwise; then record the GPU protection itself.
        if kind & MEM_RESERVE != 0
            && let Some((page_at, page_size)) = page_aligned_range(at as usize, size)
        {
            larp_gpu::title_memory_gpu_writable(page_at, page_size);
        }
        note_gpu_protection(at as usize, size, asked);
    }
    at
}

static BACKED: Mutex<BTreeMap<usize, (usize, u32)>> = Mutex::new(BTreeMap::new());

fn back(at: usize, size: usize, combined: bool) {
    let Some((id, _)) = larp_gpu::um::pool(size as u64, combined) else {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            size,
            "unified memory: no pool for committed graphics memory; copies there as before"
        );
        larp_gpu::um::refuse();
        return;
    };
    if !larp_gpu::um::alias(id, 0, size, at) {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            size,
            "unified memory: committed graphics memory not shown by the driver; copies there as before"
        );
        larp_gpu::um::pool_gone(id);
        larp_gpu::um::refuse();
        return;
    }
    unsafe { ResetWriteWatch(at as *const c_void, size) };
    BACKED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(at, (size, id));
}

fn unback(at: usize) {
    let Some((size, id)) = BACKED.lock().unwrap_or_else(|e| e.into_inner()).remove(&at) else {
        return;
    };
    larp_gpu::um::unalias(at, size);
    larp_gpu::um::pool_gone(id);
}

/// What the title asks its memory to be (the console's protection, with the
/// bits that say how each processor reaches it: 0x200 uncached, 0x400
/// write-combined, 0x800 and on the GPU's): said for the 1st, 2nd, 4th.. time of
/// each, with how much so far. (For placing it: memory the CPU reaches
/// uncached or write-combined is memory it does not read.)
fn note_protection(protect: u32, kind: u32, flags: u64, at: usize, size: usize) {
    type Seen = std::collections::HashMap<(u32, u32, u64), (u64, usize)>;
    static SEEN: std::sync::Mutex<Option<Seen>> = std::sync::Mutex::new(None);
    let (n, bytes) = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let e = seen
            .get_or_insert_with(Default::default)
            .entry((protect, kind, flags))
            .or_default();
        *e = (e.0 + 1, e.1 + size);
        *e
    };
    if n.is_power_of_two() {
        tracing::info!(
            "title memory asked for as protection {protect:#x}, kind {kind:#x}, flags {flags:#x}: {n} times, {} MB, last {at:#x}+{size:#x}",
            bytes >> 20
        );
    }
}

/// `MEMORY_BASIC_INFORMATION` (the console's first 0x30 bytes are the
/// same), then the XMem flags and tag.
#[repr(C)]
pub struct BasicInformation {
    host: MEMORY_BASIC_INFORMATION,
    flags: u64,
    tag_code: u32,
    tag: [u8; 4],
}

// shortcut: every committed page reports graphics memory and no tag, since
// all of it is GPU-reachable here (the title's BVH builder, the
// only caller, wants graphics memory); remember the flags of
// `XMemVirtualAlloc` regions if a title tells CPU-only memory apart.
pub extern "system" fn XMemVirtualQuery(
    process: HANDLE,
    address: *const c_void,
    out: *mut BasicInformation,
) -> BOOL {
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: the title passes room for the whole structure; the host
    // fails on a null one.
    unsafe {
        if VirtualQueryEx(process, address, out.cast(), size) == 0 {
            return 0;
        }
        let info = &mut *out;
        let page = address as usize & !(PAGE - 1);
        if info.host.State != MEM_COMMIT
            && process == GetCurrentProcess()
            && larp_gpu::um::lazy::state(page) == larp_gpu::um::lazy::Kind::Pending
        {
            const MEM_PRIVATE: u32 = 0x2_0000;
            info.host.BaseAddress = page as *mut c_void;
            info.host.RegionSize = larp_gpu::um::lazy::bound_run(page, 1 << 30).max(PAGE);
            info.host.State = MEM_COMMIT;
            info.host.Protect = PAGE_READWRITE;
            info.host.Type = MEM_PRIVATE;
        }
        info.flags = if info.host.State == MEM_COMMIT {
            GRAPHICS
        } else {
            0
        };
        info.tag_code = 0;
        info.tag = [0; 4];
    }
    1
}

// `XMemAlloc` attributes: alignment as log2 (5 bits at 24, 4 bytes and up
// from 2), then the memory type, then bit 33: a 32-bit address.
const ALIGNMENT_SHIFT: u64 = 24;
const ALLOC_32BIT: u64 = 1 << 33;
/// Our block header: the block's size and alignment, just below the
/// pointer handed out.
const HEADER: usize = 2 * size_of::<usize>();

fn layout(size: usize, attributes: u64) -> Option<Layout> {
    // An alignment of at least 16 leaves room for the header.
    let align = 1usize << (attributes >> ALIGNMENT_SHIFT & 0x1f).max(4);
    Layout::from_size_align(size.checked_add(align)?, align).ok()
}

type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;
type FreeRoutine = extern "system" fn(*mut c_void, u64);

/// The allocation and free routines the title's exe exports as
/// `__XMemAllocationHooks__` (the title does): `XMemAlloc` and
/// `XMemFree` call them, for the title's own calls and its middleware's;
/// the `…Default` exports do not.
fn hooks() -> [usize; 2] {
    static AT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let at = match AT.get() {
        Some(&at) => at,
        // Looked up once the title is mapped, which is before it runs.
        None => match crate::runtime::main_image() {
            Some(base) => *AT.get_or_init(|| {
                use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
                // SAFETY: a mapped image and a NUL-terminated name.
                let at = unsafe {
                    GetProcAddress(base as _, c"__XMemAllocationHooks__".as_ptr().cast())
                }
                .map_or(0, |f| f as usize);
                tracing::info!(found = at != 0, "xmem allocation hooks");
                at
            }),
            None => 0,
        },
    };
    if at == 0 {
        return [0; 2];
    }
    // SAFETY: the export is two routine pointers.
    unsafe { (at as *const [usize; 2]).read() }
}

/// The title's general allocator, for middleware too: its hook if it has
/// one, else [`XMemAllocDefault`].
pub extern "system" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    match hooks()[0] {
        0 => XMemAllocDefault(size, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let alloc: AllocRoutine = unsafe { std::mem::transmute(hook) };
            alloc(size, attributes)
        }
    }
}

/// See [`XMemAlloc`].
pub extern "system" fn XMemFree(address: *mut c_void, attributes: u64) {
    match hooks()[1] {
        0 => XMemFreeDefault(address, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let free: FreeRoutine = unsafe { std::mem::transmute(hook) };
            free(address, attributes)
        }
    }
}

/// The system allocator behind [`XMemAlloc`].
pub extern "system" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    if attributes & ALLOC_32BIT == 0 && size >= PAGE {
        let align = 1usize << (attributes >> ALIGNMENT_SHIFT & 0x1f).max(4);
        if align <= larp_gpu::um::CELL
            && let Some(total) = size.checked_add(align)
        {
            let block = allocate_unified(total);
            if !block.is_null() {
                unsafe {
                    let user = block.cast::<u8>().add(align);
                    user.sub(HEADER)
                        .cast::<[usize; 2]>()
                        .write([UNIFIED_BLOCK, align]);
                    return user.cast();
                }
            }
        }
    }
    if attributes & ALLOC_32BIT != 0 {
        return XMemVirtualAlloc(
            std::ptr::null_mut(),
            size,
            MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | ADDRESS_32BIT,
            PAGE_READWRITE,
        );
    }
    let Some(layout) = layout(size, attributes) else {
        return std::ptr::null_mut();
    };
    // shortcut: the host heap's addresses lie above 2^40, unlike the
    // console's; nothing seen builds ray-tracing structures in this memory
    // (the title uses its GPU heap). Sub-allocate from a
    // reservation below 2^40 if one does.
    // SAFETY: the layout has a non-zero size.
    let block = unsafe { alloc(layout) };
    if block.is_null() {
        tracing::warn!(size, "XMemAllocDefault: the host heap is out of memory");
        return block.cast();
    }
    // SAFETY: the block holds the alignment (at least the header) and then
    // `size` bytes.
    let user = unsafe {
        let user = block.add(layout.align());
        user.sub(HEADER)
            .cast::<[usize; 2]>()
            .write([layout.size(), layout.align()]);
        user
    };
    title_commit_sized(layout.size());
    user.cast()
}

/// Frees what [`XMemAllocDefault`] returned, given the same attributes.
pub extern "system" fn XMemFreeDefault(address: *mut c_void, attributes: u64) {
    if address.is_null() {
        return;
    }
    // SAFETY: the address came from `XMemAlloc` with these attributes: a
    // whole reservation, or a header-prefixed block.
    unsafe {
        if attributes & ALLOC_32BIT != 0 {
            title_release(address as usize);
            VirtualFree(address, 0, MEM_RELEASE);
            return;
        }
        let user = address.cast::<u8>();
        let [size, align] = user.sub(HEADER).cast::<[usize; 2]>().read();
        if size == UNIFIED_BLOCK {
            let block = user.sub(align);
            title_release(block as usize);
            larp_gpu::title_memory_freed(block as usize, 0);
            unback(block as usize);
            larp_gpu::um::span_gone(block as usize);
            VirtualFree(block.cast(), 0, MEM_RELEASE);
            return;
        }
        title_uncommit_sized(size);
        dealloc(
            user.sub(align),
            Layout::from_size_align_unchecked(size, align),
        );
    }
}

/// A retail console has no tools memory.
pub extern "system" fn XMemIsToolsMemAvailable() -> BOOL {
    0
}

/// The count of pages the title asks for its alias pool, 0 when not known
/// ([`alias_pool_pages`]). Kept as a compatibility hook for the title's
/// patched alias-pool size; unified-memory pools back the physical pages.
static ALIAS_POOL_PAGES: AtomicUsize = AtomicUsize::new(0);

/// Records the title's alias-pool page count. Call before the title runs.
pub fn alias_pool_pages(count: usize) {
    ALIAS_POOL_PAGES.store(count, Ordering::Relaxed);
}

// Physical pages: on the console, 64 KiB frames a title maps into its own
// reservations, at more than one address if it likes. Here each allocation
// is a pagefile-backed section, its pages are 64 KiB slices of it, and a
// mapping is a view of consecutive slices in place of a host placeholder.

const PAGE: usize = 64 << 10;

const UNIFIED_HANDLE: usize = 0x7556_0000_0000;

const UNIFIED_BLOCK: usize = usize::MAX;

struct Section {
    handle: HANDLE,
    um: u32,
    pages: usize,
    home: Mutex<Home>,
}

/// Where a section's pool lies.
struct Home {
    /// The driver's view of the whole pool.
    window: usize,
}

impl Section {
    /// Where bytes of `n` pages from page `index` on can be written,
    /// whether or not the pages are mapped anywhere.
    fn window(&self, index: usize, n: usize) -> Option<usize> {
        let home = self.home.lock().unwrap_or_else(|e| e.into_inner());
        (index + n <= self.pages && home.window != 0).then(|| home.window + index * PAGE)
    }
}

// SAFETY: a section handle may be used from any thread.
unsafe impl Send for Section {}
// SAFETY: as above.
unsafe impl Sync for Section {}

impl Drop for Section {
    fn drop(&mut self) {
        title_physical_sub(self.pages * PAGE);
        larp_gpu::title_memory_section_gone(self.handle as usize);
        larp_gpu::um::pool_gone(self.um);
    }
}

/// Where a page lives, or what a view starts with: a section and a page
/// index in it.
#[derive(Clone)]
struct Slice {
    section: Arc<Section>,
    index: usize,
}

#[derive(Default)]
struct Physical {
    /// What each mapped 64 KiB page of title memory shows, by its address:
    /// what keeps its section alive while it is mapped.
    views: HashMap<usize, Slice>,
}

/// The title's pages by number.
struct Pages {
    next_page: usize,
    pages: HashMap<usize, Slice>,
}

impl Slice {
    /// The addresses the title sees this page at.
    fn shown(&self) -> Vec<usize> {
        larp_gpu::page_shown_at(self.section.handle as usize, (self.index * PAGE) as u64)
    }
}

/// The views, changed by the title's mapping calls; held for as long as
/// those take (the host maps, commits and unmaps under it).
static PHYSICAL: LazyLock<Mutex<Physical>> = LazyLock::new(Default::default);

/// Waits for [`PHYSICAL`] (a lazy global's mutex): calls, microseconds, the
/// longest, and those over a millisecond.
static PHYSICAL_WAITS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn physical() -> MutexGuard<'static, Physical> {
    let started = std::time::Instant::now();
    let guard = PHYSICAL.lock().unwrap_or_else(|e| e.into_inner());
    note_call(&PHYSICAL_WAITS, started.elapsed().as_micros() as u64);
    guard
}

/// The title's pages. Apart from the views: DirectStorage looks pages up at
/// every request, from 24 workers, and used to wait there for the title's
/// mapping calls (12,000 waits of 1 to 170 ms in a load of 90 s). Written
/// only where the title allocates or frees pages. Taken after [`PHYSICAL`]
/// where both are.
static PAGES: LazyLock<RwLock<Pages>> = LazyLock::new(|| {
    RwLock::new(Pages {
        // Page numbers are opaque to titles; 0 stays unused.
        next_page: 0x10_0000,
        pages: HashMap::new(),
    })
});

fn page_table() -> RwLockReadGuard<'static, Pages> {
    PAGES.read().unwrap_or_else(|e| e.into_inner())
}

fn page_table_mut() -> RwLockWriteGuard<'static, Pages> {
    PAGES.write().unwrap_or_else(|e| e.into_inner())
}

/// `count` is in and out (pages wanted, pages given); all or nothing here.
pub extern "system" fn XMemAllocatePhysicalPages(
    flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> BOOL {
    if count.is_null() || pages.is_null() {
        return 0;
    }
    // SAFETY: checked non-null.
    let n = unsafe { *count };
    let Some(size) = n.checked_mul(PAGE).filter(|&s| s > 0) else {
        return 0;
    };
    let Some((id, window)) = larp_gpu::um::pool(size as u64, false) else {
        larp_gpu::um::refuse();
        tracing::warn!(
            mb = size >> 20,
            flags = format_args!("{flags:#x}"),
            "XMemAllocatePhysicalPages: the card driver could not back the pages"
        );
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
        return 0;
    };
    tracing::info!(
        mb = size >> 20,
        flags = format_args!("{flags:#x}"),
        "XMemAllocatePhysicalPages"
    );
    let handle = (UNIFIED_HANDLE | id as usize) as HANDLE;
    larp_gpu::title_memory_section(handle as usize);
    larp_gpu::um::lazy::warm_pool(id);
    let section = Arc::new(Section {
        handle,
        um: id,
        pages: n,
        home: Mutex::new(Home { window }),
    });
    // Title-owned DRAM: one count per 64 KiB page, however it is mapped.
    title_physical_add(size);
    let mut table = page_table_mut();
    let first = table.next_page;
    table.next_page += n * FRAMES;
    for index in 0..n {
        let slice = Slice {
            section: section.clone(),
            index,
        };
        table.pages.insert(first + index * FRAMES, slice);
    }
    // Title memory is touched without our locks: a fault there may wait for
    // a mapping call, which takes them.
    drop(table);
    for index in 0..n {
        // SAFETY: the title passes room for `n` page numbers.
        unsafe { pages.add(index).write(first + index * FRAMES) };
    }
    1
}

/// Page numbers count 4 KiB frames, so a 64 KiB page's is a multiple of
/// 16: the title keeps them as 21-bit `number >> 4` and rebuilds
/// them with `<< 4` (128 GiB of pages at most).
const FRAMES: usize = PAGE >> 12;

/// Pages still mapped stay readable through their views until unmapped.
pub extern "system" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> BOOL {
    if pages.is_null() {
        return 0;
    }
    // SAFETY: the title passes `n` page numbers.
    let numbers = unsafe { std::slice::from_raw_parts(pages, n) }.to_vec();
    let mut table = page_table_mut();
    // Dropped without the lock: the last page of a section unmaps its window.
    let gone: Vec<Slice> = numbers
        .iter()
        .filter_map(|number| table.pages.remove(number))
        .collect();
    drop(table);
    drop(gone);
    1
}

/// A view of our own on consecutive slices of one section, committed and
/// writable, unmapped when dropped.
/// The pages behind bytes `[offset, offset + len)` of `pages` (64 KiB
/// each), as runs of consecutive slices of one section: each run's first
/// slice and its length in pages. One look at the page table. `None`
/// if a page is unknown or `pages` ends early.
fn runs(pages: &[usize], offset: usize, len: usize) -> Option<Vec<(Slice, usize)>> {
    let end = offset.checked_add(len)?;
    let pages = pages.get(offset / PAGE..end.div_ceil(PAGE))?;
    let table = page_table();
    let mut runs: Vec<(Slice, usize)> = Vec::new();
    for page in pages {
        let Some(slice) = table.pages.get(page) else {
            tracing::warn!(
                page,
                offset,
                len,
                "a physical page the title does not own (any more)"
            );
            return None;
        };
        match runs.last_mut() {
            Some((first, n))
                if Arc::ptr_eq(&first.section, &slice.section)
                    && slice.index == first.index + *n =>
            {
                *n += 1;
            }
            _ => runs.push((slice.clone(), 1)),
        }
    }
    Some(runs)
}

/// Whether the title owns every page under bytes `[offset, offset + len)`.
pub(crate) fn pages_known(pages: &[usize], offset: usize, len: usize) -> bool {
    let table = page_table();
    pages
        .get(offset / PAGE..(offset + len).div_ceil(PAGE))
        .is_some_and(|pages| pages.iter().all(|page| table.pages.contains_key(page)))
}

/// Where the title sees the pages under bytes `[offset, offset + len)` now,
/// in order (for the streaming trace: whether that changed while a request
/// wrote them).
pub(crate) fn pages_shown(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let numbers = pages
        .get(offset / PAGE..(offset + len).div_ceil(PAGE))
        .unwrap_or_default();
    let slices: Vec<Slice> = {
        let table = page_table();
        numbers
            .iter()
            .filter_map(|n| table.pages.get(n))
            .cloned()
            .collect()
    };
    let mut at: Vec<(usize, usize)> = slices
        .iter()
        .flat_map(|slice| slice.shown())
        .map(|at| (at, PAGE))
        .collect();
    at.sort_unstable();
    at
}

/// Copies `data` into physical pages, from `offset` bytes into the first,
/// whether or not they are mapped anywhere (DirectStorage destinations).
/// False if a page is unknown.
pub(crate) fn write_physical(pages: &[usize], offset: usize, data: &[u8]) -> bool {
    let Some(runs) = runs(pages, offset, data.len()) else {
        return false;
    };
    let (mut within, mut done) = (offset % PAGE, 0);
    for (slice, n) in &runs {
        let k = (n * PAGE - within).min(data.len() - done);
        let Some(at) = slice.section.window(slice.index, *n) else {
            return false;
        };
        // SAFETY: bytes of the pool's view, which `runs` holds; the title's
        // other uses of them race as on the console.
        unsafe {
            std::ptr::copy_nonoverlapping(data[done..].as_ptr(), (at + within) as *mut u8, k)
        };
        (within, done) = (0, done + k);
    }
    true
}

/// Bytes `[offset, offset + len)` of physical pages, writable in place
/// until dropped: DirectStorage decodes into it instead of a buffer it
/// would then copy.
pub(crate) struct PageWindow {
    at: usize,
    #[expect(dead_code, reason = "held for the view")]
    section: Arc<Section>,
    len: usize,
}

impl PageWindow {
    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: bytes of the pool's view, which the section holds, ours
        // alone as far as the runtime goes (other views alias them, as the
        // console's do).
        unsafe { std::slice::from_raw_parts_mut(self.at as *mut u8, self.len) }
    }
}

/// A window on bytes `[offset, offset + len)` of `pages` when they are
/// consecutive pages of one allocation (how titles usually hand them out);
/// `None` otherwise (pages of several allocations, out of order, or
/// unknown), which `write_physical` then handles or reports.
pub(crate) fn page_window(pages: &[usize], offset: usize, len: usize) -> Option<PageWindow> {
    let runs = runs(pages, offset, len)?;
    let [(slice, n)] = runs.as_slice() else {
        return None;
    };
    Some(PageWindow {
        at: slice.section.window(slice.index, *n)? + offset % PAGE,
        section: slice.section.clone(),
        len,
    })
}

/// The title addresses that show bytes `[offset, offset + len)` of `pages`
/// now, byte for byte, as runs (address, bytes) in address order: a write
/// to the pages through a view of our own ([`page_window`],
/// [`write_physical`]) lands there too, and nothing that watches those
/// addresses sees it. Empty if no view shows them. Byte for byte, not by
/// whole pages: the title packs several small textures into one page and
/// fills each with a request of its own.
pub(crate) fn shown_at(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let Some(end) = offset.checked_add(len) else {
        return Vec::new();
    };
    let first = offset / PAGE;
    let Some(touched) = pages.get(first..end.div_ceil(PAGE)) else {
        return Vec::new();
    };
    let slices: Vec<Option<Slice>> = {
        let table = page_table();
        touched
            .iter()
            .map(|page| table.pages.get(page).cloned())
            .collect()
    };
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    for (i, slice) in slices.iter().enumerate() {
        let Some(slice) = slice else { continue };
        // The bytes of this page that the write covers.
        let lo = if i == 0 { offset % PAGE } else { 0 };
        let hi = (end - (first + i) * PAGE).min(PAGE);
        pieces.extend(slice.shown().into_iter().map(|at| (at + lo, hi - lo)));
    }
    pieces.sort_unstable();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (at, bytes) in pieces {
        match runs.last_mut() {
            Some((start, n)) if *start + *n == at => *n += bytes,
            _ => runs.push((at, bytes)),
        }
    }
    runs
}

/// DirectStorage has put bytes `[offset, offset + len)` of `pages` into memory,
/// through a view of our own: the GPU side is told where the title sees them,
/// so that what it copied there before they arrived (a texture uploaded when
/// its view was written holds whatever the pages held then) is copied again.
/// Call when the bytes are there.
pub(crate) fn pages_written(pages: &[usize], offset: usize, len: usize) {
    if len == 0 {
        return;
    }
    for (at, bytes) in shown_at(pages, offset, len) {
        larp_gpu::stream_completed(at, bytes);
    }
}

/// What the title's mapping calls cost since the last asking, for the
/// streaming log, counted only while that log is on: calls, pages,
/// milliseconds in all, the longest one's and waiting for the lock; the same
/// of the GPU's page-mapping copies ([`plan_aliases`]; calls and
/// milliseconds).
static MAPPING: [std::sync::atomic::AtomicU64; 7] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 7];

pub(crate) fn map_costs() -> Option<String> {
    let n: [u64; 7] = std::array::from_fn(|i| MAPPING[i].swap(0, Ordering::Relaxed));
    let time = |i: usize| matches!(i, 2 | 3 | 4 | 6);
    (n[0] + n[5] > 0).then(|| {
        let all: Vec<String> = n
            .iter()
            .enumerate()
            .map(|(i, &n)| if time(i) { n / 1_000_000 } else { n })
            .map(|n| n.to_string())
            .collect();
        all.join("\t")
    })
}

/// Counts a mapping call when dropped.
struct Costed {
    started: std::time::Instant,
    /// `None`: a copy of mappings.
    pages: Option<usize>,
    waited: u64,
}

fn streaming_log_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("LARP_DSTORAGE_LOG").is_some()
            || std::env::var_os("VICTORY_DSTORAGE_LOG").is_some()
    })
}

impl Costed {
    fn begin(pages: Option<usize>) -> Option<Costed> {
        streaming_log_on().then(|| Costed {
            started: std::time::Instant::now(),
            pages,
            waited: 0,
        })
    }
}

impl Drop for Costed {
    fn drop(&mut self) {
        let ns = self.started.elapsed().as_nanos() as u64;
        let Some(pages) = self.pages else {
            MAPPING[5].fetch_add(1, Ordering::Relaxed);
            MAPPING[6].fetch_add(ns, Ordering::Relaxed);
            return;
        };
        for (i, n) in [1, pages as u64, ns].into_iter().enumerate() {
            MAPPING[i].fetch_add(n, Ordering::Relaxed);
        }
        MAPPING[3].fetch_max(ns, Ordering::Relaxed);
        MAPPING[4].fetch_add(self.waited, Ordering::Relaxed);
    }
}

/// The title's streaming thread runs below normal priority, as do sixteen
/// workers of ours when pipelines are made; on the console nothing else wants
/// its core. Called where that thread maps and submits: lifts a thread that is
/// below normal to above it.
pub(crate) fn lift_thread() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    // SAFETY: plain calls on this thread.
    unsafe {
        let thread = GetCurrentThread();
        if matches!(GetThreadPriority(thread), -2..0) {
            SetThreadPriority(thread, THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }
}

/// The title's reservations of 64 KiB pages for 32-bit graphics memory:
/// base and bytes (one, of 185 MB, in the tested title).
static LOW_RESERVATIONS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// Maps `n` pages at `address`, in place of what is mapped there; null
/// `pages` unmaps. Returns `address`, or null if a page or the host fails.
pub extern "system" fn XMemMapPhysicalPages(
    address: *mut c_void,
    n: usize,
    pages: *const usize,
) -> *mut c_void {
    let base = address as usize;
    // Read before any lock is taken: a fault in title memory may wait for
    // the mapping call that holds them.
    // SAFETY: the title passes `n` page numbers, or null.
    let pages =
        (!pages.is_null()).then(|| unsafe { std::slice::from_raw_parts(pages, n) }.to_vec());
    #[cfg(feature = "diagnostics")]
    count_change(n, !pages.is_null());
    let mut costed = Costed::begin(Some(n));
    let _zone = larp_tracy::zone!("title: XMemMapPhysicalPages", "{n} pages");
    let mut physical = physical();
    if let Some(costed) = &mut costed {
        costed.waited = costed.started.elapsed().as_nanos() as u64;
    }
    if base % PAGE != 0 || n == 0 {
        tracing::warn!(
            address = format_args!("{base:#x}"),
            n,
            "XMemMapPhysicalPages: not whole pages"
        );
        return std::ptr::null_mut();
    }
    let _changing = larp_gpu::title_memory_remapping(base, n * PAGE);
    let ops = match &pages {
        Some(numbers) => {
            let table = page_table();
            let ops = numbers
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    table
                        .pages
                        .get(p)
                        .cloned()
                        .map(|s| Op::new(base + i * PAGE, Some(s)))
                })
                .collect::<Option<Vec<_>>>();
            let Some(ops) = ops else {
                tracing::warn!("XMemMapPhysicalPages: unknown page");
                return std::ptr::null_mut();
            };
            ops
        }
        None => (0..n).map(|i| Op::new(base + i * PAGE, None)).collect(),
    };
    if bind::apply(&mut physical, ops) {
        address
    } else {
        std::ptr::null_mut()
    }
}

/// One page at each address; null `pages`, or a page number 0, unmaps
/// (the title passes 0 for addresses to clear).
pub extern "system" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    n: usize,
    pages: *const usize,
) -> BOOL {
    if addresses.is_null() {
        return 0;
    }
    #[cfg(feature = "diagnostics")]
    {
        // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
        let (addresses, pages) = unsafe {
            (
                std::slice::from_raw_parts(addresses, n),
                (!pages.is_null()).then(|| std::slice::from_raw_parts(pages, n)),
            )
        };
        let clear = |i: usize| pages.is_none_or(|p| p[i] == 0);
        let runs = (0..n)
            .filter(|&i| i == 0 || addresses[i] as usize != addresses[i - 1] as usize + PAGE || clear(i) != clear(i - 1))
            .count();
        larp_gpu::mapping_note(0, 1);
        larp_gpu::mapping_note(1, n as u64);
        larp_gpu::mapping_note(2, runs as u64);
    }
    #[cfg(feature = "diagnostics")]
    let _scattering = {
        struct Scattering;
        impl Drop for Scattering {
            fn drop(&mut self) {
                IN_SCATTER.set(false);
            }
        }
        IN_SCATTER.set(true);
        Scattering
    };
    lift_thread();
    if n > 1 {
        let wanted: Vec<(usize, usize)> = (0..n)
            .map(|i| unsafe {
                (
                    *addresses.add(i) as usize,
                    if pages.is_null() { 0 } else { *pages.add(i) },
                )
            })
            .collect();
        if wanted.iter().all(|(at, _)| at % PAGE == 0) {
            let mut i = 0;
            while i < n {
                let (base, page) = wanted[i];
                let mut j = i + 1;
                while j < n
                    && j - i < GROUP
                    && wanted[j].0 == base + (j - i) * PAGE
                    && (wanted[j].1 == 0) == (page == 0)
                {
                    j += 1;
                }
                let numbers =
                    (page != 0).then(|| wanted[i..j].iter().map(|v| v.1).collect::<Vec<_>>());
                if XMemMapPhysicalPages(
                    base as *mut _,
                    j - i,
                    numbers.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
                )
                .is_null()
                {
                    return 0;
                }
                i = j;
            }
            return 1;
        }
    }
    for i in 0..n {
        // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
        let (address, page) = unsafe {
            (
                *addresses.add(i),
                if pages.is_null() || *pages.add(i) == 0 {
                    std::ptr::null()
                } else {
                    pages.add(i)
                },
            )
        };
        if XMemMapPhysicalPages(address, 1, page).is_null() {
            return 0;
        }
    }
    1
}

#[cfg(feature = "diagnostics")]
thread_local! {
    /// Whether the thread is in `XMemMapPhysicalPagesScatter`.
    static IN_SCATTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Diagnostics: an `XMemMapPhysicalPages` call of `n` pages, mapping them
/// (`map`) or clearing them, counted by who called.
#[cfg(feature = "diagnostics")]
#[inline(never)]
fn count_change(n: usize, map: bool) {
    let origin = if IN_SCATTER.get() {
        larp_gpu::MappingOrigin::Scatter
    } else {
        use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
        let mut frame = std::ptr::null_mut();
        // SAFETY: room for one frame.
        let found = unsafe { RtlCaptureStackBackTrace(2, 1, &mut frame, std::ptr::null_mut()) } == 1;
        larp_gpu::MappingOrigin::Title {
            at: if found { frame as usize } else { 0 },
            image: crate::runtime::main_image().unwrap_or(0),
        }
    };
    larp_gpu::mapping_change(origin, map, n as u64);
}

/// For the alias pool's layout on the host (`larp_gpu::regions::pool_pages`):
/// each 64 KiB page of `[from, to)` a view shows now, as its address and the
/// physical page it shows (section handle, place in section).
fn mapped_pages(from: usize, to: usize, out: &mut Vec<(usize, [usize; 2])>) -> bool {
    let physical = match PHYSICAL.try_lock() {
        Ok(physical) => physical,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return false,
    };
    let mut pages: Vec<(usize, [usize; 2])> = physical
        .views
        .iter()
        .filter(|(at, _)| **at >= from && **at < to)
        .map(|(&at, slice)| {
            (
                at,
                [slice.section.handle as usize, slice.index],
            )
        })
        .collect();
    pages.sort_unstable_by_key(|p| p.0);
    out.extend(pages);
    true
}

/// The GPU's page-mapping copies (`larp_gpu`, queue
/// `CopyPageMappingsBatchX`): the title maps pages into a pool view, then
/// has the GPU map them into its tiled heap. Each range `(to, from, len)`
/// shows at `to` the physical pages shown at `from` (`from` 0 unmaps).
/// Looked up now, done when what returns is called; false if a source page
/// is not mapped physical memory.
pub(crate) fn plan_aliases(ranges: &[(u64, u64, u64)]) -> Box<dyn FnOnce() -> bool + Send> {
    let pages: Vec<(usize, Option<usize>)> = ranges
        .iter()
        .flat_map(|&(to, from, len)| {
            (0..len as usize)
                .step_by(PAGE)
                .map(move |k| (to as usize + k, (from != 0).then_some(from as usize + k)))
        })
        .collect();
    if pages
        .iter()
        .any(|p| p.0 % PAGE != 0 || p.1.is_some_and(|from| from % PAGE != 0))
    {
        tracing::warn!("a page-mapping copy of not whole pages");
        return Box::new(|| false);
    }
    let mut found = true;
    let planned: Vec<(usize, Option<Slice>)> = {
        let physical = physical();
        let mut given: HashMap<usize, Option<Slice>> = HashMap::new();
        pages
            .iter()
            .map(|&(to, from)| {
                let slice = from.and_then(|from| match given.get(&from) {
                    Some(slice) => slice.clone(),
                    None => physical.views.get(&from).cloned(),
                });
                found &= from.is_none() || slice.is_some();
                given.insert(to, slice.clone());
                (to, slice)
            })
            .collect()
    };
    Box::new(move || {
        let _costed = Costed::begin(None);
        lift_thread();
        let mut ok = found;
        let mut at = 0;
        while at < planned.len() {
            let mut physical = physical();
            let mut ops: Vec<Op> = Vec::new();
            let mut touched = std::collections::HashSet::new();
            for (to, slice) in &planned[at..] {
                if ops.len() == GROUP || !touched.insert(*to) {
                    break;
                }
                ops.push(Op::new(*to, slice.clone()));
                at += 1;
            }
            let from = ops.iter().map(|op| op.at).min().unwrap_or(0);
            let to = ops.iter().map(|op| op.at + PAGE).max().unwrap_or(from);
            let _changing = larp_gpu::title_memory_remapping(from, to - from);
            ok &= bind::apply(&mut physical, ops);
        }
        ok
    })
}

/// Pages changed under the locks at once.
const GROUP: usize = 64;

/// A page of address space to unmap and, with a slice, map anew.
struct Op {
    at: usize,
    slice: Option<Slice>,
}

impl Op {
    fn new(at: usize, slice: Option<Slice>) -> Op {
        Op { at, slice }
    }
}

/// Reports memory the host would not give: at the Windows commit limit to
/// `crashes.log`, since the title usually faults soon after on the null it
/// gets; otherwise as a warning.
fn commit_refused(len: usize, what: &str, error: std::io::Error) {
    if error.raw_os_error() == Some(ERROR_COMMITMENT_LIMIT as i32) {
        let mut info = PERFORMANCE_INFORMATION {
            cb: size_of::<PERFORMANCE_INFORMATION>() as u32,
            ..Default::default()
        };
        // SAFETY: the buffer and size describe a writable PERFORMANCE_INFORMATION.
        let queried = unsafe { K32GetPerformanceInfo(&mut info, info.cb) } != 0;
        larp_loader::log_crash(&commit_limit_message(
            len,
            what,
            &error,
            queried.then_some(&info),
        ));
    } else {
        tracing::warn!(len, %error, "committing {what} failed");
    }
}

fn commit_limit_message(
    len: usize,
    what: &str,
    error: &std::io::Error,
    info: Option<&PERFORMANCE_INFORMATION>,
) -> String {
    let mut message = format!(
        "VIctory: Windows commit limit reached while committing {len} bytes of {what}: {error}.\n"
    );
    if let Some(info) = info {
        use std::fmt::Write;

        let committed = info.CommitTotal * info.PageSize / MIB;
        let limit = info.CommitLimit * info.PageSize / MIB;
        let _ = writeln!(
            message,
            "System commit: {committed} MiB of {limit} MiB in use."
        );
    }
    message.push_str(
        "Close other applications or increase the Windows paging file size, then retry.\n",
    );
    message
}

/// The oldest layout we know; newer titles pass other flag values (Minecraft
/// 0x20000001) and read the same leading fields.
#[repr(C)]
#[derive(Debug, Default)]
pub struct WorkingSet {
    pub title_limit: usize,
    pub title_used: usize,
    pub tools_limit: usize,
    pub tools_used: usize,
    pub stack_used: u32,
    pub physical_pages: u32,
    pub gpu_optimal_limit: usize,
    pub gpu_optimal_used: usize,
    pub tools_gpu_optimal_limit: usize,
    pub tools_gpu_optimal_used: usize,
    pub kernel_pool_used: u32,
    pub kernel_pool_limit: u32,
}

/// XMemGetWorkingSetStatistics calls (see [`note_call`]).
static ASKS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The title's budget and what the title itself uses. No tools memory: a
/// retail console.
// shortcut: all fields are filled whatever the flags ask for, and use is
// not split by bandwidth class (GPU-optimal use reads 0); track
// allocations per class if a title budgets from that field.
pub extern "system" fn XMemGetWorkingSetStatistics(
    _which: u32,
    out: *mut WorkingSet,
) -> BOOL {
    if out.is_null() {
        return 0;
    }
    let started = std::time::Instant::now();
    // The process figure is only for the diagnostic line: `title_used` is
    // title-owned memory (see [`title_used`]), not everything this process
    // committed (the layer's pools, copies and caches, wine and vkd3d).
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    let (gpu_optimal, standard) = larp_gpu::console::current().title_memory();
    let committed = TITLE_VIRTUAL.load(Ordering::Relaxed);
    let physical = TITLE_PHYSICAL.load(Ordering::Relaxed);
    let stats = WorkingSet {
        // Retail console semantics, kept: the budget the title streams
        // against shrinks only by what it handed to the system. The host's
        // larger unified budget is not title memory (see the single-budget
        // recommendation in the response and docs/strix-halo.md).
        title_limit: gpu_optimal + standard - TRANSFERRED.load(Ordering::Relaxed),
        title_used: title_used(),
        gpu_optimal_limit: gpu_optimal,
        ..Default::default()
    };
    // What the title is told, logged at the first asking and at every
    // 1,024th: "used" is now the title's own committed memory and physical
    // pages; `process_mb` keeps the old process-wide figure beside it so a
    // mismatch stays visible. The layer's memory is not in either the
    // budget or the title's use, and a title that budgets its streaming
    // from these two figures sees its own use, not the process's.
    let us = started.elapsed().as_micros() as u64;
    note_call(&ASKS, us);
    static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let asked = ASKED.fetch_add(1, Ordering::Relaxed);
    if asked.is_multiple_of(1024) {
        tracing::info!(
            asked = asked + 1,
            which = _which,
            limit_mb = stats.title_limit >> 20,
            used_mb = stats.title_used >> 20,
            committed_mb = committed >> 20,
            physical_mb = physical >> 20,
            process_mb = counters.PagefileUsage >> 20,
            host_budget_mb = larp_gpu::um::unified_budget() >> 20,
            calls = ASKS[CALLS].load(Ordering::Relaxed),
            ms = ASKS[US].load(Ordering::Relaxed) / 1000,
            max_ms = ASKS[MOST_US].load(Ordering::Relaxed) / 1000,
            over_1ms = ASKS[OVER_MS].load(Ordering::Relaxed),
            physical_calls = PHYSICAL_WAITS[CALLS].load(Ordering::Relaxed),
            physical_ms = PHYSICAL_WAITS[US].load(Ordering::Relaxed) / 1000,
            physical_max_ms = PHYSICAL_WAITS[MOST_US].load(Ordering::Relaxed) / 1000,
            physical_over_1ms = PHYSICAL_WAITS[OVER_MS].load(Ordering::Relaxed),
            "the title asks how much memory it uses"
        );
    }
    // SAFETY: checked non-null; the title passes room for the structure.
    unsafe { out.write(stats) };
    1
}

/// Hands title memory (standard, in 2 MiB pages) to the system. The other
/// transfers involve tools memory, which a retail console has none of.
pub extern "system" fn XMemTransferMemory(kind: u32, size: usize) -> BOOL {
    const TITLE_TO_SYSTEM: u32 = 0;
    tracing::info!(kind, size, "XMemTransferMemory");
    if size == 0 {
        return 1;
    }
    let Some(size) = size.checked_next_multiple_of(2 * MIB) else {
        return 0;
    };
    let standard = larp_gpu::console::current().title_memory().1;
    let moved = kind == TITLE_TO_SYSTEM
        && TRANSFERRED
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                t.checked_add(size).filter(|&t| t <= standard)
            })
            .is_ok();
    moved.into()
}

/// The title's own `VirtualFree`. What the GPU side noted of the memory goes
/// first: the address may be other memory's the moment it is free.
extern "system" fn title_virtual_free(address: *mut c_void, size: usize, kind: u32) -> BOOL {
    const MEM_COALESCE_PLACEHOLDERS: u32 = 1;
    // Splitting and joining placeholders changes nothing they show.
    if kind & (MEM_PRESERVE_PLACEHOLDER | MEM_COALESCE_PLACEHOLDERS) == 0 {
        if kind & MEM_RELEASE != 0 {
            title_release(address as usize);
            unback(address as usize);
            larp_gpu::um::span_gone(address as usize);
        } else if kind & MEM_DECOMMIT != 0 {
            title_uncommit(address as usize, (address as usize).saturating_add(size));
        }
        larp_gpu::um::lazy::eager(address as usize, size, false);
        larp_gpu::title_memory_freed(address as usize, size);
    }
    // SAFETY: the title's own arguments.
    let ok = unsafe { VirtualFree(address, size, kind) };
    if ok != 0
        && kind & MEM_COALESCE_PLACEHOLDERS != 0
        && let Some((page_at, page_size)) = page_aligned_range(address as usize, size)
    {
        larp_gpu::title_memory_gpu_writable(page_at, page_size);
    }
    ok
}

/// The title's own `VirtualProtect`. The console's GPU protection bits ride
/// along in `protect` (`PAGE_GRAPHICS_*`), which the host does not know: they
/// are decoded for the GPU side and the host is given the CPU bits alone.
extern "system" fn title_virtual_protect(
    address: *const c_void,
    size: usize,
    protect: u32,
    old: *mut u32,
) -> BOOL {
    // SAFETY: the title's own arguments.
    let host = match protect & HOST_PROTECTION {
        0 => PAGE_NOACCESS,
        p => p,
    };
    let ok = unsafe { VirtualProtect(address, size, host, old) };
    if ok != 0 {
        note_gpu_protection(address as usize, size, protect);
    }
    ok
}

fn reserve_unified(size: usize, kind: u32) -> *mut c_void {
    let space = larp_gpu::um::SPACE;
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: (1usize << 32) as *mut c_void,
        HighestEndingAddress: (space.1 - 1) as *mut c_void,
        Alignment: larp_gpu::um::CELL,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null_mut(),
            size.next_multiple_of(larp_gpu::um::CELL),
            kind,
            PAGE_READWRITE,
            &mut parameter,
            1,
        )
    }
}

fn allocate_unified(size: usize) -> *mut c_void {
    let at = reserve_unified(size, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH);
    if !at.is_null() {
        // The host committed the whole rounded cell, not just `size`.
        let committed = size.next_multiple_of(larp_gpu::um::CELL);
        title_commit(at as usize, committed);
        larp_gpu::title_memory_allocated(at as usize, size);
        larp_gpu::um::span(at as usize, size.next_multiple_of(larp_gpu::um::CELL));
        back(at as usize, size.next_multiple_of(4096), false);
    }
    at
}

extern "system" fn title_virtual_alloc(
    address: *mut c_void,
    size: usize,
    kind: u32,
    protect: u32,
) -> *mut c_void {
    let backed = address.is_null()
        && kind & MEM_COMMIT != 0
        && kind & !(MEM_COMMIT | MEM_RESERVE | MEM_WRITE_WATCH | 0x10_0000) == 0
        && protect == PAGE_READWRITE
        && size >= PAGE;
    if backed {
        let at = allocate_unified(size);
        if !at.is_null() {
            return at;
        }
    }
    let at = unsafe { VirtualAlloc(address, size, kind, protect) };
    if !at.is_null() {
        if kind & MEM_COMMIT != 0 {
            title_commit(at as usize, size);
        }
        if !address.is_null() && kind & MEM_COMMIT != 0 {
            larp_gpu::um::lazy::eager(at as usize, size, true);
        }
    }
    at
}

pub(crate) fn module() -> HleModule {
    larp_gpu::regions::mapped_pages_from(mapped_pages);
    // The title's GPU page-mapping copies (`CopyPageMappingsBatchX`) map
    // pages through the same physical-page table as XMemMapPhysicalPages.
    larp_gpu::resource::use_page_planner(plan_aliases);
    HleModule {
        name: "xmem",
        dlls: &[
            "xmem.dll",
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-memory-*",
        ],
        exports: vec![
            crate::HleExport {
                name: "VirtualFree",
                address: title_virtual_free as *const () as usize,
            },
            crate::HleExport {
                name: "VirtualProtect",
                address: title_virtual_protect as *const () as usize,
            },
            crate::HleExport {
                name: "VirtualAlloc",
                address: title_virtual_alloc as *const () as usize,
            },
            hle_export!(XMemAlloc),
            hle_export!(XMemFree),
            hle_export!(XMemAllocDefault),
            hle_export!(XMemFreeDefault),
            hle_export!(XMemIsToolsMemAvailable),
            hle_export!(XMemAllocatePhysicalPages),
            hle_export!(XMemFreePhysicalPages),
            hle_export!(XMemMapPhysicalPages),
            hle_export!(XMemMapPhysicalPagesScatter),
            hle_export!(XMemVirtualAlloc),
            hle_export!(XMemVirtualQuery),
            hle_export!(XMemGetWorkingSetStatistics),
            hle_export!(XMemTransferMemory),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::PAGE_READONLY;

    /// The memory statistics are process globals: the tests that change or
    /// read them run one at a time.
    static STATS_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn gpu_protection_bits_classify_shader_access() {
        use GpuProtection::{Clear, Keep, ReadOnly};
        // Read-only GPU bits without a writable one forbid shader writes.
        assert_eq!(classify_gpu_protection(PAGE_GRAPHICS_READONLY), ReadOnly);
        assert_eq!(classify_gpu_protection(PAGE_GRAPHICS_EXECUTE), ReadOnly);
        assert_eq!(
            classify_gpu_protection(PAGE_GRAPHICS_EXECUTE_READ),
            ReadOnly
        );
        assert_eq!(
            classify_gpu_protection(PAGE_READWRITE | PAGE_GRAPHICS_READONLY),
            ReadOnly
        );
        // A writable bit wins, whatever read bit sits beside it.
        assert_eq!(classify_gpu_protection(PAGE_GRAPHICS_READWRITE), Clear);
        assert_eq!(
            classify_gpu_protection(PAGE_GRAPHICS_EXECUTE_READWRITE),
            Clear
        );
        assert_eq!(
            classify_gpu_protection(PAGE_GRAPHICS_READONLY | PAGE_GRAPHICS_EXECUTE_READWRITE),
            Clear
        );
        // No GPU bit names no read-only access: the pages are treated as
        // writable, forgetting what was known.
        assert_eq!(classify_gpu_protection(PAGE_READWRITE), Clear);
        assert_eq!(classify_gpu_protection(PAGE_NOACCESS), Clear);
        // NOACCESS alone is a placeholder's, not a read-only range.
        assert_eq!(classify_gpu_protection(PAGE_GRAPHICS_NOACCESS), Keep);
        // NOACCESS with a read-only bit still forbids shader writes.
        assert_eq!(
            classify_gpu_protection(PAGE_GRAPHICS_NOACCESS | PAGE_GRAPHICS_READONLY),
            ReadOnly
        );
    }

    #[test]
    fn gpu_protection_ranges_are_page_aligned() {
        assert_eq!(page_aligned_range(0, 4096), None);
        assert_eq!(page_aligned_range(0x1234, 0), None);
        assert_eq!(page_aligned_range(0x1234, 1), Some((0x1000, 0x1000)));
        assert_eq!(page_aligned_range(0x2000, 0x1000), Some((0x2000, 0x1000)));
        assert_eq!(page_aligned_range(0x2345, 0x2000), Some((0x2000, 0x3000)));
    }

    fn statistics() -> WorkingSet {
        let mut stats = WorkingSet::default();
        assert_eq!(XMemGetWorkingSetStatistics(0x2000_0001, &mut stats), 1);
        stats
    }

    fn query(address: *const c_void) -> BasicInformation {
        // SAFETY: plain data; zero is a valid value.
        let mut info: BasicInformation = unsafe { std::mem::zeroed() };
        // SAFETY: a pseudo handle needs no closing.
        let process = unsafe { GetCurrentProcess() };
        assert_eq!(XMemVirtualQuery(process, address, &mut info), 1);
        info
    }

    #[test]
    fn alloc_honours_alignment_and_frees() {
        let _stats = STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (field, align) in [(0, 16), (4, 16), (0xc, 4096), (0x10, 64 * 1024)] {
            let attributes = field << ALIGNMENT_SHIFT | 1 << 29; // a graphics type
            let p = XMemAlloc(100, attributes);
            assert!(!p.is_null());
            assert_eq!(p as usize % align, 0, "field {field:#x}");
            // SAFETY: 100 bytes were allocated.
            unsafe { p.cast::<u8>().write_bytes(0xab, 100) };
            XMemFree(p, attributes);
        }
        let p = XMemAlloc(4096, ALLOC_32BIT);
        assert!(!p.is_null() && (p as usize) < 1 << 32);
        XMemFree(p, ALLOC_32BIT);
    }

    #[test]
    fn virtual_alloc_meets_console_constraints() {
        let _stats = STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        const GPU_READ_WRITE: u32 = 0x2000;
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            4 * MIB,
            PAGES_2M | MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | 7 << 12, // 40-bit addresses
            PAGE_READWRITE | GPU_READ_WRITE,
        );
        assert!(!p.is_null());
        assert_eq!(p as usize % (2 * MIB), 0);
        assert!((p as usize) < 1 << 40);
        let info = query(p);
        assert_eq!(info.host.State, MEM_COMMIT);
        assert_eq!(info.host.Protect, PAGE_READWRITE);
        assert_eq!(info.flags & GRAPHICS, GRAPHICS);
        // Write-watched, for the GPU side's copies.
        let (mut found, mut count, mut granularity) = ([0usize; 4], 4, 0);
        // SAFETY: room for `count` addresses.
        let watched = unsafe {
            windows_sys::Win32::System::Memory::GetWriteWatch(
                0,
                p,
                4 * MIB,
                found.as_mut_ptr().cast(),
                &mut count,
                &mut granularity,
            )
        };
        assert_eq!(watched, 0);
        // SAFETY: our own reservation (through the title's free, so the
        // memory accounting is given it back).
        assert_ne!(title_virtual_free(p, 0, MEM_RELEASE), 0);
        assert_eq!(query(p).flags, 0);
        // No address field: above the 32-bit range and below 2^40, where
        // the console keeps it.
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            16 << 30,
            MEM_RESERVE,
            GRAPHICS,
            PAGE_NOACCESS,
        );
        assert!(!p.is_null() && (p as usize) >= 1 << 32, "{p:p}");
        assert!((p as usize) + (16 << 30) <= 1 << 40, "{p:p}");
        // SAFETY: our own reservation.
        assert_ne!(title_virtual_free(p, 0, MEM_RELEASE), 0);
    }

    #[test]
    fn transfers_shrink_the_title_budget() {
        let _stats = STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = statistics();
        assert_eq!(XMemTransferMemory(0, 128 * MIB - 1), 1);
        assert_eq!(XMemTransferMemory(2, MIB), 0, "no tools memory");
        let standard = larp_gpu::console::current().title_memory().1;
        assert_eq!(XMemTransferMemory(0, standard), 0, "over budget");
        let after = statistics();
        assert_eq!(before.title_limit - after.title_limit, 128 * MIB);
        // A transfer only shrinks the console budget; it moves no bytes here,
        // so the title's live memory is unchanged (and not counted twice).
        assert_eq!(before.title_used, after.title_used);
    }

    #[test]
    fn statistics_count_title_memory_not_the_process() {
        let _stats = STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = statistics();

        // Memory of the layer or the rest of the process: committed with the
        // host's own `VirtualAlloc`, not through a title export. It must not
        // move the title's figure.
        const LAYER: usize = 2 * MIB;
        // SAFETY: our own process, plain arguments.
        let layer = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                LAYER,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        assert!(!layer.is_null());
        // Touch it, so the commit is real and in the process's working set.
        // SAFETY: the allocation is `LAYER` bytes.
        unsafe { layer.cast::<u8>().write_bytes(0xa5, LAYER) };
        assert_eq!(statistics().title_used, before.title_used);
        // SAFETY: our own allocation.
        assert_ne!(unsafe { VirtualFree(layer, 0, MEM_RELEASE) }, 0);

        // A reservation is address space, not memory in use.
        let reserved = XMemVirtualAlloc(
            std::ptr::null_mut(),
            MIB,
            MEM_RESERVE,
            GRAPHICS,
            PAGE_NOACCESS,
        );
        assert!(!reserved.is_null());
        assert_eq!(statistics().title_used, before.title_used);
        assert_ne!(title_virtual_free(reserved, 0, MEM_RELEASE), 0);
        assert_eq!(statistics().title_used, before.title_used);

        // A title commit counts once and leaves on release. 4 KiB with a
        // protection that keeps it off the alias path is still the same
        // commit accounting.
        let title = XMemVirtualAlloc(
            std::ptr::null_mut(),
            4096,
            MEM_RESERVE | MEM_COMMIT,
            GRAPHICS,
            PAGE_READONLY,
        );
        assert!(!title.is_null());
        assert_eq!(statistics().title_used, before.title_used + 4096);
        assert_eq!(title_virtual_free(title, 0, MEM_RELEASE), 1);
        assert_eq!(statistics().title_used, before.title_used);

        // The host-heap blocks behind `XMemAlloc` are title memory too.
        let heap = XMemAlloc(100, 1 << 29);
        assert!(!heap.is_null());
        assert!(statistics().title_used > before.title_used);
        XMemFree(heap, 1 << 29);
        assert_eq!(statistics().title_used, before.title_used);
    }

    #[test]
    fn partial_decommit_takes_back_only_its_pages() {
        let _stats = STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = statistics();
        let pages = 3 * 4096;
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            pages,
            MEM_RESERVE | MEM_COMMIT,
            GRAPHICS,
            PAGE_READONLY,
        );
        assert!(!p.is_null());
        assert_eq!(statistics().title_used, before.title_used + pages);
        // The middle page goes back; the two sides stay committed.
        assert_ne!(
            title_virtual_free(p.cast::<u8>().wrapping_add(4096).cast(), 4096, MEM_DECOMMIT),
            0
        );
        assert_eq!(statistics().title_used, before.title_used + 2 * 4096);
        assert_eq!(title_virtual_free(p, 0, MEM_RELEASE), 1);
        assert_eq!(statistics().title_used, before.title_used);
    }

    #[test]
    fn title_physical_pages_count_once() {
        let _stats = STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = statistics();
        // The page pools add one count per 64 KiB page; views and aliases of
        // the same pages do not touch these counters (mapping calls never do).
        title_physical_add(3 * PAGE);
        assert_eq!(statistics().title_used, before.title_used + 3 * PAGE);
        title_physical_sub(3 * PAGE);
        assert_eq!(statistics().title_used, before.title_used);
    }

    #[test]
    fn statistics_export_takes_no_commit_lock() {
        let _stats = STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Warm the once-only paths (the first asking logs and may look up the
        // unified budget) before the lock is held.
        let _ = statistics();
        let held = TITLE_COMMITS.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = std::sync::mpsc::channel();
        let asking = std::thread::spawn(move || {
            let mut stats = WorkingSet::default();
            let result = XMemGetWorkingSetStatistics(0x2000_0001, &mut stats);
            let _ = tx.send((result, stats.title_used));
        });
        let answered = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        assert!(
            answered.is_ok(),
            "the statistics export waited for a title commit's lock"
        );
        asking.join().unwrap();
        assert_eq!(answered.unwrap().0, 1);
    }

    #[test]
    fn statistics_have_the_console_layout() {
        assert_eq!(size_of::<WorkingSet>(), 0x50);
        assert_eq!(size_of::<BasicInformation>(), 0x40);
        assert_eq!(std::mem::offset_of!(WorkingSet, gpu_optimal_limit), 0x28);
    }

    #[test]
    fn commit_limit_report_includes_request_and_system_commit() {
        let error = std::io::Error::from_raw_os_error(ERROR_COMMITMENT_LIMIT as i32);
        let info = PERFORMANCE_INFORMATION {
            CommitTotal: 512,
            CommitLimit: 768,
            PageSize: 4096,
            ..Default::default()
        };
        let report = commit_limit_message(4 * MIB, "physical pages", &error, Some(&info));
        assert!(report.contains("4194304 bytes of physical pages"));
        assert!(report.contains("2 MiB of 3 MiB in use"));
        let fallback = commit_limit_message(4 * MIB, "virtual memory", &error, None);
        assert!(fallback.contains("4194304 bytes of virtual memory"));
        for report in [&report, &fallback] {
            assert!(report.contains("os error 1455"));
            assert!(report.contains("Windows paging file size"));
        }
        assert!(!fallback.contains("System commit:"));
    }

    #[test]
    fn low_4gb_guard_reserves_below_4gib_and_releases_cleanly() {
        reserve_low_4gb();
        let held = *LOW_GUARD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (at, size) = held.expect("expected low-4GiB guard reservation to succeed");
        assert!(at > 0 && size >= 64 * MIB);
        assert!(at.checked_add(size).is_some_and(|end| end <= (u32::MAX as usize) + 1));
        assert!(release_low_4gb());
        assert!(!release_low_4gb());
    }
}
