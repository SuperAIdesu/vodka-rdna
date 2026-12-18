use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
use windows_sys::Win32::System::Memory as mem;

use crate::inplace::Placed;

mod cpu_reservation;
pub mod lazy;
pub(crate) use cpu_reservation::{cpu_ask, cpu_pointer};

// Local compatibility helpers for subsystems the target crate does not
// carry yet. They keep the unified-memory core compiling and off by default;
// call-site integration can replace them with the real hooks.

fn port_heap_said() {}

fn ledger_hidden(_at: usize, _len: usize) {}

fn ledger_shown(_at: usize, _len: usize, _id: u32, _offset: u64) {}

fn action_memory_on() -> bool {
    false
}

fn records_mirrored(_chunk: usize, _buffer: &ID3D12Resource, _bytes: u64) {}

const K64: usize = 64 << 10;

pub const CELL: usize = 4 << 20;
pub const SPACE: (usize, usize) = (CELL, 1 << 37);

const APPLICATION_INFO: u32 = 0;
const INSTANCE_CREATE_INFO: u32 = 1;
const DEVICE_QUEUE_CREATE_INFO: u32 = 2;
const DEVICE_CREATE_INFO: u32 = 3;
const MEMORY_ALLOCATE_INFO: u32 = 5;
const EXPORT_MEMORY_ALLOCATE_INFO: u32 = 1_000_072_002;
const MEMORY_MAP_INFO: u32 = 1_000_271_000;
const MEMORY_UNMAP_INFO: u32 = 1_000_271_001;
const MEMORY_ALIAS_INFO_RADV: u32 = 1_000_999_001;
const API_1_4: u32 = (1 << 22) | (4 << 12);
const OPAQUE_WIN32: u32 = 2;
const HOST_VISIBLE: u32 = 2;
const HOST_COHERENT: u32 = 4;
const HOST_CACHED: u32 = 8;
const RAM_KIND: u32 = HOST_VISIBLE | HOST_COHERENT;
const READ_WRITE: u32 = 3;
const INTEGRATED: u32 = 1;
const ALIAS_SPACE: u32 = 0x8000_0000;
const HIDDEN: u32 = 0x4000_0000;
const REVEAL: u32 = 0x2000_0000;
const STRIDE: usize = 2 << 30;
const CHUNK: usize = 0xf000_0000;

#[repr(C)]
struct ApplicationInfo {
    kind: u32,
    next: *const c_void,
    name: *const u8,
    version: u32,
    engine: *const u8,
    engine_version: u32,
    api: u32,
}

#[repr(C)]
struct InstanceCreateInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    application: *const ApplicationInfo,
    layers: u32,
    layer_names: *const *const u8,
    extensions: u32,
    extension_names: *const *const u8,
}

#[repr(C)]
struct DeviceProperties {
    api: u32,
    driver: u32,
    vendor: u32,
    device: u32,
    kind: u32,
    name: [u8; 256],
    rest: [u64; 128],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MemoryType {
    flags: u32,
    heap: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MemoryHeap {
    size: u64,
    flags: u32,
}

#[repr(C)]
struct MemoryProperties {
    types: u32,
    kinds: [MemoryType; 32],
    heaps: u32,
    heap: [MemoryHeap; 16],
}

#[repr(C)]
struct QueueCreateInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    family: u32,
    count: u32,
    priorities: *const f32,
}

#[repr(C)]
struct DeviceCreateInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    queues: u32,
    queue_infos: *const QueueCreateInfo,
    layers: u32,
    layer_names: *const *const u8,
    extensions: u32,
    extension_names: *const *const u8,
    features: *const c_void,
}

#[repr(C)]
struct ExportInfo {
    kind: u32,
    next: *const c_void,
    handles: u32,
}

#[repr(C)]
struct AllocateInfo {
    kind: u32,
    next: *const c_void,
    size: u64,
    memory_type: u32,
}

#[repr(C)]
struct AliasInfo {
    kind: u32,
    next: *const c_void,
    address: *mut c_void,
    size: u64,
    protection: u32,
}

#[repr(C)]
struct MapInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    memory: u64,
    offset: u64,
    size: u64,
}

#[repr(C)]
struct UnmapInfo {
    kind: u32,
    next: *const c_void,
    flags: u32,
    memory: u64,
}

type CreateInstance =
    unsafe extern "system" fn(*const InstanceCreateInfo, *const c_void, *mut usize) -> i32;
type EnumerateDevices = unsafe extern "system" fn(usize, *mut u32, *mut usize) -> i32;
type GetProperties = unsafe extern "system" fn(usize, *mut DeviceProperties);
type GetMemoryProperties = unsafe extern "system" fn(usize, *mut MemoryProperties);
type CreateDevice =
    unsafe extern "system" fn(usize, *const DeviceCreateInfo, *const c_void, *mut usize) -> i32;
type Allocate =
    unsafe extern "system" fn(usize, *const AllocateInfo, *const c_void, *mut u64) -> i32;
type Free = unsafe extern "system" fn(usize, u64, *const c_void);
type Map = unsafe extern "system" fn(usize, u64, u64, u64, u32, *mut *mut c_void) -> i32;
type Map2 = unsafe extern "system" fn(usize, *const MapInfo, *mut *mut c_void) -> i32;
type Unmap2 = unsafe extern "system" fn(usize, *const UnmapInfo) -> i32;

pub(crate) static VRAM_READ: AtomicU64 = AtomicU64::new(0);

static VRAM_LOW: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);
static VRAM_HIGH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Pool {
    memory: u64,
    bytes: u64,
    views: u64,
    dead: bool,
    /// Whether the CARD marks of `places` already say `alone` as it
    /// stands: the marks are re-asserted only when that changes. Every
    /// new view of a many-place pool used to re-walk them all — the
    /// driving-stall census found the marking ~100 % redundant (the
    /// whole map, again and again, up to 22 M pages a window).
    carded: bool,
    places: Vec<(usize, usize)>,
}

struct State {
    pools: Vec<Option<Pool>>,
    views: BTreeMap<usize, (usize, u32)>,
    spans: BTreeMap<usize, usize>,
    cpu_spans: BTreeMap<usize, usize>,
    mirrors: BTreeMap<usize, (ID3D12Heap, ID3D12Resource, u64)>,
    phases: BTreeMap<(usize, u64), ID3D12Resource>,
    refused: bool,
    seq: u64,
    changed: VecDeque<(u64, usize, usize)>,
}

const CHANGES: usize = 1 << 16;

impl State {
    fn touched(&mut self, at: usize, len: usize) {
        self.seq += 1;
        if self.changed.len() == CHANGES {
            self.changed.pop_front();
        }
        self.changed.push_back((self.seq, at, len));
    }
}

struct Um {
    device: usize,
    allocate: Allocate,
    free: Free,
    map: Map,
    map2: Map2,
    unmap2: Unmap2,
    ram: u32,
    /// The title's share of host memory, as found at startup.
    budget: u64,
    anchor: u64,
    state: Mutex<State>,
}

unsafe impl Send for Um {}
unsafe impl Sync for Um {}

static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// What the console gives a title, and so the least it is given here when
/// the host has that much.
const TITLE_AT_LEAST: u64 = 13 * (1 << 30) + (1 << 29);

const PAGES: usize = 1 << 21;
static COVER: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static WANTED: AtomicU64 = AtomicU64::new(0);
static MIRRORED: AtomicU64 = AtomicU64::new(0);
static MIRROR_GPU: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
static MIRROR_BUFFER: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
static MIRROR_HEAP: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
static SHOWN: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static CARD: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
// The alias ABI installs 4 KiB pages, including partial console (64 KiB)
// pages. Counting the enclosing console page would misattribute its RAM
// neighbours to the BAR and would not prove a complete GPU mapping.
const PTE: usize = 4096;
static VRAM_PTES: [AtomicU64; SPACE.1 / (64 * PTE)] =
    [const { AtomicU64::new(0) }; SPACE.1 / (64 * PTE)];

fn pte_words(a: usize, b: usize) -> impl Iterator<Item = (usize, u64)> {
    let (first, end) = (a / PTE, b.div_ceil(PTE));
    (first / 64..end.div_ceil(64)).map(move |i| {
        let lo = first.saturating_sub(i * 64);
        let hi = (end - i * 64).min(64);
        (i, (u64::MAX << lo) & (u64::MAX >> (64 - hi)))
    })
}

fn mark_vram(at: usize, len: usize, set: bool) {
    let (a, b) = (at.max(SPACE.0), at.saturating_add(len).min(SPACE.1));
    if a >= b {
        return;
    }
    for (i, mask) in pte_words(a, b) {
        if mask == u64::MAX {
            VRAM_PTES[i].store(if set { mask } else { 0 }, Ordering::Release);
        } else if set {
            VRAM_PTES[i].fetch_or(mask, Ordering::Release);
        } else {
            VRAM_PTES[i].fetch_and(!mask, Ordering::Release);
        }
    }
}

static REFUSED: AtomicBool = AtomicBool::new(false);

fn pages(at: usize, len: usize) -> std::ops::Range<usize> {
    (at >> 16)..(at.saturating_add(len).saturating_add(K64 - 1) >> 16).min(PAGES)
}

fn mark(map: &[AtomicU64], at: usize, len: usize, on: bool) {
    // Whole words at a time where the run covers them: a scene change
    // binds thousands of pages and one atomic each was a hitch's worth.
    // What the atomics return says whether the word was already in the
    // asked state: the census (`MARKS`) tells re-marked pages from ones
    // whose state the call is the first to set. The driving-stall
    // census found it ~100 % re-marked (the whole map, every second),
    // so a word already in the asked state is left alone — a load in
    // place of a locked atomic. Racing writers keep their order: a
    // skipped word was in the asked state when read, and a concurrent
    // opposite write after it would have won over the atomic as well.
    let first = at >> 16;
    let last = (at.saturating_add(len).saturating_add(K64 - 1) >> 16).min(PAGES);
    let head = first.div_ceil(64) * 64;
    let tail = last / 64 * 64;
    let bit_of = |page: usize| 1u64 << (page % 64);
    for page in first..last.min(head) {
        let bit = bit_of(page);
        let cur = map[page / 64].load(Ordering::Relaxed);
        if on {
            if cur & bit == 0 {
                map[page / 64].fetch_or(bit, Ordering::Release);
                census(1, 0);
            } else {
                census(0, 1);
            }
        } else if cur & bit != 0 {
            map[page / 64].fetch_and(!bit, Ordering::Release);
            census(1, 0);
        } else {
            census(0, 1);
        }
    }
    if tail > head {
        for word in head / 64..tail / 64 {
            let cur = map[word].load(Ordering::Relaxed);
            if on {
                if cur != u64::MAX {
                    map[word].fetch_or(u64::MAX, Ordering::Release);
                }
                census((!cur).count_ones(), cur.count_ones());
            } else {
                if cur != 0 {
                    map[word].fetch_and(0, Ordering::Release);
                }
                census(cur.count_ones(), (!cur).count_ones());
            }
        }
    }
    for page in tail.max(head)..last {
        let bit = bit_of(page);
        let cur = map[page / 64].load(Ordering::Relaxed);
        if on {
            if cur & bit == 0 {
                map[page / 64].fetch_or(bit, Ordering::Release);
                census(1, 0);
            } else {
                census(0, 1);
            }
        } else if cur & bit != 0 {
            map[page / 64].fetch_and(!bit, Ordering::Release);
            census(1, 0);
        } else {
            census(0, 1);
        }
    }
}

/// The marking census: pages whose state a call changed, pages it found
/// already in the asked state.
static MARKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn census(changed: u32, redone: u32) {
    MARKS[0].fetch_add(u64::from(changed), Ordering::Relaxed);
    MARKS[1].fetch_add(u64::from(redone), Ordering::Relaxed);
}

/// The frame-rate line's marking half: pages changed, pages re-marked.
pub(crate) fn marks_line(frames: f64) {
    let changed = MARKS[0].swap(0, Ordering::Relaxed) as f64 / frames;
    let redone = MARKS[1].swap(0, Ordering::Relaxed) as f64 / frames;
    tracing::info!(
        "page marking per frame: {changed:.0} pages changed state, {redone:.0} found already marked ({:.0} % redundant)",
        100.0 * redone / (changed + redone).max(1.0)
    );
}

fn marked(map: &[AtomicU64], at: usize, len: usize) -> impl Iterator<Item = bool> + '_ {
    pages(at, len.max(1)).map(|page| map[page / 64].load(Ordering::Acquire) & 1 << (page % 64) != 0)
}

fn inside(at: usize, len: usize) -> bool {
    at >= SPACE.0 && at.checked_add(len.max(1)).is_some_and(|end| end <= SPACE.1)
}

fn card(pool: &mut Pool) {
    let alone = !pool.dead && pool.places.len() == 1;
    if pool.carded == alone {
        return;
    }
    pool.carded = alone;
    for &(at, len) in &pool.places {
        mark(&CARD, at, len, alone);
    }
}

fn recover(state: &State, at: usize, len: usize) {
    let first = at >> 16;
    let last = (at.saturating_add(len).saturating_add(K64 - 1) >> 16).min(PAGES);
    for page in first..last {
        let bit = 1u64 << (page % 64);
        if covered(state, page << 16, (page + 1) << 16) {
            COVER[page / 64].fetch_or(bit, Ordering::Release);
        } else {
            COVER[page / 64].fetch_and(!bit, Ordering::Release);
        }
    }
}

fn want(at: usize, len: usize) {
    if at < SPACE.0 || len == 0 {
        return;
    }
    let first = (at - SPACE.0) / STRIDE;
    let last = (at + len - 1 - SPACE.0) / STRIDE;
    for chunk in first..=last.min(63) {
        WANTED.fetch_or(1 << chunk, Ordering::Release);
    }
}

pub(crate) fn covers(at: u64, len: u64) -> bool {
    let end = at.saturating_add(len.max(1));
    if at < SPACE.0 as u64 || end > SPACE.1 as u64 {
        return false;
    }
    let (first, last) = ((at >> 16) as usize, ((end - 1) >> 16) as usize);
    (first..=last).all(|page| COVER[page / 64].load(Ordering::Acquire) & 1 << (page % 64) != 0)
}

pub(crate) fn gpu_at(at: u64, len: u64) -> Option<u64> {
    if !covers(at, len) {
        return None;
    }
    let chunk = (at as usize - SPACE.0) / STRIDE;
    let base = (SPACE.0 + chunk * STRIDE) as u64;
    if at - base + len > CHUNK as u64 {
        return None;
    }
    match MIRROR_GPU.get(chunk)?.load(Ordering::Acquire) {
        0 => None,
        gpu => {
            lazy::want(at as usize, len as usize);
            Some(gpu + (at - base))
        }
    }
}

pub(crate) fn mirror_at(at: u64, len: u64) -> Option<(ID3D12Resource, u64)> {
    if !covers(at, len) {
        return None;
    }
    let found = mirror_over(at, len)?;
    lazy::want(at as usize, len as usize);
    Some(found)
}

pub(crate) fn mirror_over(at: u64, len: u64) -> Option<(ID3D12Resource, u64)> {
    if at < SPACE.0 as u64 || at.saturating_add(len) > SPACE.1 as u64 {
        return None;
    }
    let chunk = (at as usize - SPACE.0) / STRIDE;
    let base = SPACE.0 + chunk * STRIDE;
    let offset = at - base as u64;
    if offset + len > CHUNK.min(SPACE.1 - base) as u64 {
        return None;
    }
    if let Some((_, buffer, _)) = mirrored(chunk) {
        return Some((buffer, offset));
    }
    let um = get()?;
    let mut state = um.state();
    if !state.mirrors.contains_key(&chunk) {
        if state.refused {
            return None;
        }
        mirror(&mut state, chunk)?;
    }
    let (_, buffer, _) = state.mirrors.get(&chunk)?;
    Some((buffer.clone(), offset))
}

pub(crate) fn mirrors() -> Vec<(usize, ID3D12Resource, u64)> {
    let Some(um) = get() else {
        return Vec::new();
    };
    let state = um.state();
    state
        .mirrors
        .iter()
        .map(|(&chunk, (_, buffer, _))| {
            (
                chunk,
                buffer.clone(),
                CHUNK.min(SPACE.1 - SPACE.0 - chunk * STRIDE) as u64,
            )
        })
        .collect()
}

pub(crate) fn mirror_wanted() {
    let missing = WANTED.load(Ordering::Acquire) & !MIRRORED.load(Ordering::Acquire);
    if missing == 0 {
        return;
    }
    let Some(um) = get() else {
        return;
    };
    let mut state = um.state();
    if state.refused {
        return;
    }
    for chunk in 0..64 {
        if missing & 1 << chunk != 0 && mirror(&mut state, chunk).is_none() {
            return;
        }
    }
}

pub(crate) fn own(bytes: usize) -> Option<usize> {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    get()?;
    let mut requirements = mem::MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: SPACE.0 as *mut c_void,
        HighestEndingAddress: (SPACE.1 - 1) as *mut c_void,
        Alignment: CELL,
    };
    let mut parameter = mem::MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = mem::MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    let bytes = bytes.next_multiple_of(CELL);
    let at = unsafe {
        mem::VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null_mut(),
            bytes,
            mem::MEM_RESERVE | mem::MEM_COMMIT,
            mem::PAGE_READWRITE,
            &mut parameter,
            1,
        )
    } as usize;
    if at == 0 {
        return None;
    }
    let (id, _) = pool(bytes as u64, false)?;
    if !alias(id, 0, bytes, at) {
        pool_gone(id);
        return None;
    }
    span(at, bytes);
    Some(at)
}

fn symbol<T: Copy>(library: *mut c_void, name: &std::ffi::CStr) -> Option<T> {
    assert_eq!(size_of::<T>(), size_of::<usize>());
    let at = unsafe { GetProcAddress(library, name.as_ptr().cast()) }?;
    Some(unsafe { std::mem::transmute_copy(&at) })
}

/// The title's share of host memory: what is free at startup less what the
/// rest of the system is kept, but never less than the console's budget.
fn host_budget() -> u64 {
    // What the machine has, not what is free: the runtime itself is what
    // fills it with the title's memory, so an "available" reading taken
    // while it runs shrinks under its own allocations.
    let Some(total) = crate::host::total_physical_ram() else {
        tracing::warn!(
            "unified memory: the host's memory is not known; the title gets the console's budget"
        );
        return crate::host::unified_budget();
    };
    if total < TITLE_AT_LEAST {
        tracing::warn!(
            mb = total >> 20,
            "unified memory: less host memory than the console gives a title; the title may run short"
        );
    }
    total
        .saturating_sub(crate::host::KEEP_FREE_HOST)
        .max(TITLE_AT_LEAST.min(total))
}

fn load() -> Option<Um> {
    port_heap_said();
    let library = unsafe { LoadLibraryA(c"vulkan-1.dll".as_ptr().cast()) };
    if library.is_null() {
        return None;
    }
    let create_instance: CreateInstance = symbol(library, c"vkCreateInstance")?;
    let enumerate: EnumerateDevices = symbol(library, c"vkEnumeratePhysicalDevices")?;
    let properties: GetProperties = symbol(library, c"vkGetPhysicalDeviceProperties")?;
    let memory_properties: GetMemoryProperties =
        symbol(library, c"vkGetPhysicalDeviceMemoryProperties")?;
    let create_device: CreateDevice = symbol(library, c"vkCreateDevice")?;
    let allocate: Allocate = symbol(library, c"vkAllocateMemory")?;
    let free: Free = symbol(library, c"vkFreeMemory")?;
    let map: Map = symbol(library, c"vkMapMemory")?;
    let map2: Map2 = symbol(library, c"vkMapMemory2")?;
    let unmap2: Unmap2 = symbol(library, c"vkUnmapMemory2")?;

    let application = ApplicationInfo {
        kind: APPLICATION_INFO,
        next: std::ptr::null(),
        name: c"victory".as_ptr().cast(),
        version: 0,
        engine: c"victory".as_ptr().cast(),
        engine_version: 0,
        api: API_1_4,
    };
    let instance_info = InstanceCreateInfo {
        kind: INSTANCE_CREATE_INFO,
        next: std::ptr::null(),
        flags: 0,
        application: &application,
        layers: 0,
        layer_names: std::ptr::null(),
        extensions: 0,
        extension_names: std::ptr::null(),
    };
    let mut instance = 0usize;
    if unsafe { create_instance(&instance_info, std::ptr::null(), &mut instance) } != 0 {
        return None;
    }
    let mut count = 8u32;
    let mut devices = [0usize; 8];
    unsafe { enumerate(instance, &mut count, devices.as_mut_ptr()) };
    let mut picked = None;
    for &physical in &devices[..count as usize] {
        let mut p: DeviceProperties = unsafe { std::mem::zeroed() };
        unsafe { properties(physical, &mut p) };
        if p.vendor != 0x1002 {
            continue;
        }
        if p.kind == INTEGRATED {
            picked = Some(physical);
            break;
        }
    }
    let physical = picked?;
    let mut memory: MemoryProperties = unsafe { std::mem::zeroed() };
    unsafe { memory_properties(physical, &mut memory) };
    let kinds = &memory.kinds[..memory.types as usize];
    let ram = kinds
        .iter()
        .position(|k| k.flags & RAM_KIND == RAM_KIND && k.flags & HOST_CACHED != 0)
        .or_else(|| kinds.iter().position(|k| k.flags & RAM_KIND == RAM_KIND))?
        as u32;
    let budget = host_budget();
    // Title pools come from the RAM (GTT) type: every pool is exported for
    // the alias ABI, and RADV spills an exported VRAM-domain BO to uncached
    // write-combined GTT when it does not fit the carve-out (it never does,
    // at these sizes) — the title's CPU side then reads its whole memory
    // uncached and its slowest loops crawl. The GTT type is the same memory,
    // cached for the CPU and as reachable by the GPU.

    let priority = 1.0f32;
    let queue = QueueCreateInfo {
        kind: DEVICE_QUEUE_CREATE_INFO,
        next: std::ptr::null(),
        flags: 0,
        family: 0,
        count: 1,
        priorities: &priority,
    };
    let extension = c"VK_KHR_external_memory_win32".as_ptr().cast::<u8>();
    let device_info = DeviceCreateInfo {
        kind: DEVICE_CREATE_INFO,
        next: std::ptr::null(),
        flags: 0,
        queues: 1,
        queue_infos: &queue,
        layers: 0,
        layer_names: std::ptr::null(),
        extensions: 1,
        extension_names: &extension,
        features: std::ptr::null(),
    };
    let mut device = 0usize;
    if unsafe { create_device(physical, &device_info, std::ptr::null(), &mut device) } != 0 {
        return None;
    }
    let mut um = Um {
        device,
        allocate,
        free,
        map,
        map2,
        unmap2,
        ram,
        budget,
        anchor: 0,
        state: Mutex::new(State {
            pools: Vec::new(),
            views: BTreeMap::new(),
            spans: BTreeMap::new(),
            cpu_spans: BTreeMap::new(),
            mirrors: BTreeMap::new(),
            phases: BTreeMap::new(),
            refused: false,
            seq: 0,
            changed: VecDeque::new(),
        }),
    };
    let (anchor, window) = um.memory(K64 as u64)?;
    um.anchor = anchor;
    let probe = unsafe {
        mem::VirtualAlloc(
            std::ptr::null(),
            K64,
            mem::MEM_RESERVE | mem::MEM_COMMIT,
            mem::PAGE_READWRITE,
        )
    };
    if probe.is_null() {
        return None;
    }
    let shown = um.show(anchor, 0, K64, probe as usize)
        && unsafe {
            (window as *mut u64).write_volatile(0x756e_6966_6965_6421);
            (probe as *const u64).read_volatile() == 0x756e_6966_6965_6421
        };
    um.hide(probe as usize, K64);
    unsafe { mem::VirtualFree(probe, 0, mem::MEM_RELEASE) };
    if !shown {
        tracing::info!(
            "unified memory: the driver does not show card memory at an address of ours"
        );
        return None;
    }
    if !um.declare(SPACE.0, SPACE.1 - SPACE.0) {
        tracing::info!("unified memory: the driver does not take the title's address space");
        return None;
    }
    if !lazy::probe(&um) {
        tracing::error!(
            "unified memory: the driver does not map title pages on demand (not the RADV that build.sh builds)"
        );
        return None;
    }
    tracing::info!(
        ram,
        budget_mb = budget >> 20,
        "unified memory: title graphics memory is the host's, shown to the title where it asks"
    );
    Some(um)
}

fn get() -> Option<&'static Um> {
    static UM: OnceLock<Option<Um>> = OnceLock::new();
    UM.get_or_init(load).as_ref()
}

impl Um {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn memory(&self, bytes: u64) -> Option<(u64, usize)> {
        self.memory_of(bytes, self.ram)
    }

    fn memory_of(&self, bytes: u64, memory_type: u32) -> Option<(u64, usize)> {
        let export = ExportInfo {
            kind: EXPORT_MEMORY_ALLOCATE_INFO,
            next: std::ptr::null(),
            handles: OPAQUE_WIN32,
        };
        let info = AllocateInfo {
            kind: MEMORY_ALLOCATE_INFO,
            next: (&raw const export).cast(),
            size: bytes,
            memory_type,
        };
        let mut memory = 0u64;
        let allocated =
            unsafe { (self.allocate)(self.device, &info, std::ptr::null(), &mut memory) };
        if allocated != 0 {
            tracing::warn!(
                mb = bytes >> 20,
                memory_type,
                result = allocated,
                "unified memory: the driver gave no memory"
            );
            return None;
        }
        let mut window = std::ptr::null_mut();
        let mapped = unsafe { (self.map)(self.device, memory, 0, u64::MAX, 0, &mut window) };
        if mapped != 0 || window.is_null() {
            tracing::warn!(
                mb = bytes >> 20,
                memory_type,
                result = mapped,
                "unified memory: the driver's memory not mapped"
            );
            unsafe { (self.free)(self.device, memory, std::ptr::null()) };
            return None;
        }
        Some((memory, window as usize))
    }

    fn show(&self, memory: u64, offset: u64, len: usize, at: usize) -> bool {
        self.show_as(memory, offset, len, at, READ_WRITE)
    }

    fn reveal(&self, at: usize, len: usize) -> bool {
        self.show_as(self.anchor, 0, len, at, REVEAL)
    }

    fn show_as(&self, memory: u64, offset: u64, len: usize, at: usize, protection: u32) -> bool {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: at as *mut c_void,
            size: 0,
            protection,
        };
        let info = MapInfo {
            kind: MEMORY_MAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory,
            offset,
            size: len as u64,
        };
        let mut out = std::ptr::null_mut();
        unsafe { (self.map2)(self.device, &info, &mut out) == 0 && out as usize == at }
    }

    fn declare(&self, at: usize, len: usize) -> bool {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: at as *mut c_void,
            size: 0,
            protection: ALIAS_SPACE,
        };
        let info = MapInfo {
            kind: MEMORY_MAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: self.anchor,
            offset: 0,
            size: len as u64,
        };
        let mut out = std::ptr::null_mut();
        unsafe { (self.map2)(self.device, &info, &mut out) == 0 }
    }

    fn hide(&self, at: usize, len: usize) -> bool {
        let alias = AliasInfo {
            kind: MEMORY_ALIAS_INFO_RADV,
            next: std::ptr::null(),
            address: at as *mut c_void,
            size: len as u64,
            protection: 0,
        };
        let info = UnmapInfo {
            kind: MEMORY_UNMAP_INFO,
            next: (&raw const alias).cast(),
            flags: 0,
            memory: self.anchor,
        };
        unsafe { (self.unmap2)(self.device, &info) == 0 }
    }
}

/// The title's share of host memory in bytes, as found at startup.
pub fn unified_budget() -> u64 {
    get().map_or(0, |um| um.budget)
}

/// Title memory is the host's memory or the title does not run.
pub fn require() {
    if get().is_none() {
        tracing::error!(
            "unified memory is not there: this needs an AMD APU (integrated GPU) with the RADV that build.sh builds"
        );
        std::process::exit(1);
    }
}

pub fn pool(bytes: u64, _combined: bool) -> Option<(u32, usize)> {
    let um = get()?;
    let (memory, window) = um.memory(bytes)?;
    let mut state = um.state();
    let id = state
        .pools
        .iter()
        .position(|p| p.is_none())
        .unwrap_or(state.pools.len());
    let pool = Some(Pool {
        memory,
        bytes,
        views: 0,
        dead: false,
        carded: false,
        places: Vec::new(),
    });
    if id == state.pools.len() {
        state.pools.push(pool);
    } else {
        state.pools[id] = pool;
    }
    STATS[0].fetch_add(bytes, Ordering::Relaxed);
    lazy::pool_opened(id, window, bytes);
    tracing::debug!(
        id,
        kb = bytes >> 10,
        "unified memory: a pool of title memory in the host's memory"
    );
    Some((id as u32, window))
}

pub fn pool_gone(id: u32) {
    let Some(um) = get() else {
        return;
    };
    let mut state = um.state();
    let Some(Some(pool)) = state.pools.get_mut(id as usize) else {
        return;
    };
    pool.dead = true;
    card(pool);
    if pool.views == 0 {
        let memory = pool.memory;
        state.pools[id as usize] = None;
        drop(state);
        let _closed = lazy::pool_closing(id as usize);
        unsafe { (um.free)(um.device, memory, std::ptr::null()) };
    }
}

pub fn alias(id: u32, offset: u64, len: usize, at: usize) -> bool {
    let shown = map(id, offset, len, at, READ_WRITE);
    if shown {
        crate::memory::whole(at, len);
    }
    shown
}

/// `MADV_HUGEPAGE` over a pool view just mapped at `at`, when
/// `VICTORY_THP=1` asks for it (the 2 MiB-page candidate of
/// docs/title-side.md §5; the chase measured 24 % at the pools' 16 GiB
/// scale). The syscall goes straight to the host kernel — this process is
/// a native Linux one under Wine, so the `syscall` instruction is ours —
/// and the flag lands on the VMA the driver's alias ABI just made; only
/// its 2 MiB-aligned parts of 2 MiB or more can ever hold a huge page, the
/// small binds stay 4 KiB as they must (they are the remapped churn).
/// Whether the alias-mapped VMAs accept shmem THP at all is the first
/// thing the hardware run reads out of `/proc/<pid>/smaps`.
fn huge_pages(at: usize, len: usize) {
    /// Whether the host kernel wants huge pages for pool memory.
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static SAID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_THP").is_some_and(|v| v == "1")) {
        return;
    }
    // MADV_HUGEPAGE = 14; madvise = 28. The first calls are logged: their
    // ranges are what the census (`/proc/<pid>/smaps`) is correlated
    // against, and the return value says whether the kernel took it.
    let mut said = 0usize;
    // SAFETY: advises the kernel about a range of our own address space.
    unsafe {
        std::arch::asm!(
            "syscall",
            in("rax") 28i64,
            in("rdi") at as i64,
            in("rsi") len as i64,
            in("rdx") 14i64,
            lateout("rax") said,
            out("rcx") _,
            out("r11") _,
        );
    }
    if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 10 {
        tracing::info!(at, len, returned = said, "VICTORY_THP: madvise MADV_HUGEPAGE");
    }
}

fn map(id: u32, offset: u64, len: usize, at: usize, protection: u32) -> bool {
    let Some(um) = get() else {
        return false;
    };
    let mut state = um.state();
    let Some(Some(pool)) = state.pools.get(id as usize) else {
        return false;
    };
    if offset + len as u64 > pool.bytes {
        return false;
    }
    let memory = pool.memory;
    forget(um, &mut state, at, len);
    state.touched(at, len);
    let shown = um.show_as(memory, offset, len, at, protection);
    if shown {
        huge_pages(at, len);
    }
    if !shown {
        ledger_hidden(at, len);
        return false;
    }
    ledger_shown(at, len, id, offset);
    VRAM_LOW.fetch_min(at, Ordering::Relaxed);
    VRAM_HIGH.fetch_max(at + len, Ordering::Relaxed);
    // The winsys accepted this mapping with aligned address, offset and size.
    mark_vram(at, len, true);
    if action_memory_on() {
        tracing::info!(start = at, bytes = len, physical = id, "IBS card map");
    }
    want_visible(&state, at, len);
    let first = state.views.is_empty();
    state.views.insert(at, (len, id));
    if first {
        let spans: Vec<(usize, usize)> = state.spans.iter().map(|(&at, &len)| (at, len)).collect();
        for (at, len) in spans {
            recover(&state, at, len);
        }
    }
    mark(&SHOWN, at, len, true);
    if let Some(Some(pool)) = state.pools.get_mut(id as usize) {
        pool.views += 1;
        pool.places.push((at, len));
        card(pool);
    }
    STATS[2].fetch_add(1, Ordering::Relaxed);
    true
}

fn forget(um: &Um, state: &mut State, at: usize, len: usize) {
    let end = at + len;
    let first = state
        .views
        .range(..=at)
        .next_back()
        .filter(|(base, view)| *base + view.0 > at)
        .map(|(base, _)| *base);
    let hit: Vec<usize> = first
        .into_iter()
        .chain(state.views.range(at + 1..end).map(|(base, _)| *base))
        .collect();
    for base in hit {
        let Some((bytes, id)) = state.views.remove(&base) else {
            continue;
        };
        let mut pieces = 0;
        let mut left: [Option<(usize, usize)>; 2] = [None; 2];
        if base < at {
            state.views.insert(base, (at - base, id));
            left[0] = Some((base, at - base));
            pieces += 1;
        }
        if base + bytes > end {
            state.views.insert(end, (base + bytes - end, id));
            left[1] = Some((end, base + bytes - end));
            pieces += 1;
        }
        let (from, to) = (base.max(at), (base + bytes).min(end));
        mark(&SHOWN, from, to - from, false);
        let Some(Some(pool)) = state.pools.get_mut(id as usize) else {
            continue;
        };
        mark(&CARD, from, to - from, false);
        mark_vram(from, to - from, false);
        if action_memory_on() {
            tracing::info!(start = from, bytes = to - from, "IBS card unmap");
        }
        pool.places.retain(|&(place, _)| place != base);
        pool.places.extend(left.into_iter().flatten());
        card(pool);
        pool.views = pool.views + pieces - 1;
        if pool.dead && pool.views == 0 {
            let memory = pool.memory;
            state.pools[id as usize] = None;
            let _closed = lazy::pool_closing(id as usize);
            unsafe { (um.free)(um.device, memory, std::ptr::null()) };
        }
    }
}

pub fn unalias(at: usize, len: usize) -> bool {
    let Some(um) = get() else {
        return false;
    };
    let mut state = um.state();
    state.touched(at, len);
    let done = um.hide(at, len);
    forget(um, &mut state, at, len);
    ledger_hidden(at, len);
    STATS[3].fetch_add(1, Ordering::Relaxed);
    done
}

fn want_visible(state: &State, at: usize, len: usize) {
    if state.cpu_spans.is_empty() {
        want(at, len);
        return;
    }
    let end = at.saturating_add(len);
    let mut p = at;
    if let Some((&base, &bytes)) = state.cpu_spans.range(..=at).next_back() {
        p = p.max(base.saturating_add(bytes).min(end));
    }
    if p >= end {
        return;
    }
    for (&base, &bytes) in state.cpu_spans.range(p..end) {
        if base > p {
            want(p, base - p);
        }
        p = p.max(base.saturating_add(bytes));
    }
    if p < end {
        want(p, end - p);
    }
}

pub fn span(at: usize, len: usize) {
    let Some(um) = get() else {
        return;
    };
    let mut state = um.state();
    state.spans.insert(at, len);
    recover(&state, at, len);
    drop(state);
    tracing::debug!(
        at = format_args!("{at:#x}"),
        kb = len >> 10,
        "unified memory: a stretch of title addresses"
    );
}

pub fn span_gone(at: usize) {
    let Some(um) = get() else {
        return;
    };
    let mut state = um.state();
    let mut gone = 0;
    if let Some(len) = state.cpu_spans.remove(&at) {
        cpu_reservation::registered(at, len);
        gone = len;
    }
    if let Some(len) = state.spans.remove(&at) {
        recover(&state, at, len);
        gone = gone.max(len);
    }
    drop(state);
    lazy::released(at, gone);
    crate::memory::let_go(at, gone);
}

pub(crate) fn holds(at: usize, len: usize) -> bool {
    inside(at, len) && marked(&SHOWN, at, len).all(|shown| shown)
}

pub(crate) fn resident(at: usize, len: usize) -> bool {
    let end = at.saturating_add(len);
    len != 0
        && at >= VRAM_LOW.load(Ordering::Relaxed)
        && end <= VRAM_HIGH.load(Ordering::Relaxed)
        && inside(at, len)
        && pte_words(at, end).all(|(i, mask)| VRAM_PTES[i].load(Ordering::Acquire) & mask == mask)
}

/// Whether any page of `[at, at + len)` is in a GPU mapping, including pages
/// shared through another title alias. A span crossing pools can still be
/// used directly when its whole GPU mirror exists.
pub(crate) fn touches_card(at: usize, len: usize) -> bool {
    let a = at.max(VRAM_LOW.load(Ordering::Relaxed)).max(SPACE.0);
    let b = at
        .saturating_add(len)
        .min(VRAM_HIGH.load(Ordering::Relaxed))
        .min(SPACE.1);
    a < b && pte_words(a, b).any(|(i, mask)| VRAM_PTES[i].load(Ordering::Acquire) & mask != 0)
}

fn all_marked(map: &[AtomicU64], at: usize, len: usize) -> bool {
    marked(map, at, len.max(1)).all(|set| set)
}

/// `[at, at + len)` is entirely in host-cached RAM pools, GPU-visible through
/// the alias ABI. Every title pool is such a pool now; a range crossing
/// unstretched title addresses or partly shown is `false`, so every caller
/// keeps its old WC/kernel behaviour for it.
pub(crate) fn cached_uma_range(at: usize, len: usize) -> bool {
    get().is_some() && len != 0 && inside(at, len) && all_marked(&SHOWN, at, len)
}

/// The cached-UMA texture policy, now the only path: direct cached hashing
/// and unchanged checks.
pub(crate) fn tex_fresh() -> bool {
    true
}

/// Texture-ahead may read title memory on cached UMA. The job's own checks
/// and its copied read keep sparse ranges safe.
pub(crate) fn tex_fresh_ahead() -> bool {
    true
}

/// Whether a texture check may read `[at, at + len)` straight from title
/// memory: a cached-UMA range, and either the whole range lies in one
/// contiguous lazy window (`windowed`) or no page of it is lazy at all. A
/// partly materialized range (holes or scattered windows) keeps the copied
/// path, which walks it through `lazy::run`; a direct read of a title address
/// that is only a reserved placeholder would fault.
pub(crate) fn tex_direct(at: usize, len: usize, windowed: bool) -> bool {
    cached_uma_range(at, len) && direct_cached_allowed(lazy::touches(at, len), windowed)
}

/// The shape of [`tex_direct`] without the mapping bitmaps.
fn direct_cached_allowed(lazy: bool, windowed: bool) -> bool {
    windowed || !lazy
}

/// Whether a texture-ahead job may read `[at, at + len)` on cached UMA. The
/// job's own checks and its copied read keep sparse ranges safe; this only
/// removes the blanket "any GPU mapping means WC" refusal.
pub(crate) fn tex_ahead_cached(at: usize, len: usize) -> bool {
    tex_fresh_ahead() && cached_uma_range(at, len)
}

/// Whether [`crate::host::read`] may use the ordinary cached copy for
/// `[at, at + len)` instead of the WC streaming read. The safety predicate is
/// deliberately narrow: the whole range is in host-cached RAM pools, every
/// GPU PTE of it is present (`resident`), and none of it is lazily
/// materialized. A partial or lazy range keeps [`crate::safecopy::read_wc`],
/// whose `lazy::run` walk and fault handler are what make sparse reads safe.
pub(crate) fn host_read_cached(at: usize, len: usize) -> bool {
    cached_uma_range(at, len) && resident(at, len) && !lazy::touches(at, len)
}

#[cfg(feature = "diagnostics")]
pub(crate) fn card_pages(at: usize, len: usize) -> usize {
    if len == 0 || !inside(at, len) {
        return 0;
    }
    marked(&CARD, at, len).filter(|&card| card).count()
}

#[cfg(feature = "diagnostics")]
pub(crate) fn card_bytes(at: usize, len: usize) -> usize {
    let a = at.max(SPACE.0).max(VRAM_LOW.load(Ordering::Relaxed));
    let b = at
        .saturating_add(len)
        .min(SPACE.1)
        .min(VRAM_HIGH.load(Ordering::Relaxed));
    if a >= b {
        return 0;
    }
    let pages: usize = pte_words(a, b)
        .map(|(i, mask)| (VRAM_PTES[i].load(Ordering::Acquire) & mask).count_ones() as usize)
        .sum();
    (pages * PTE).min(len)
}

#[cfg(feature = "diagnostics")]
pub(crate) fn mirrored_at(at: u64, len: u64) -> bool {
    if !covers(at, len) {
        return false;
    }
    let chunk = (at as usize - SPACE.0) / STRIDE;
    let base = (SPACE.0 + chunk * STRIDE) as u64;
    at - base + len <= CHUNK as u64
        && MIRROR_GPU
            .get(chunk)
            .is_some_and(|gpu| gpu.load(Ordering::Acquire) != 0)
}

#[cfg(feature = "diagnostics")]
pub(crate) struct Home {
    pub(crate) pool: u32,
    pub(crate) span: (usize, usize),
}

#[cfg(feature = "diagnostics")]
pub(crate) fn home(at: usize) -> Option<Home> {
    let state = get()?.state();
    let (&base, &(len, pool)) = state.views.range(..=at).next_back()?;
    if at >= base + len {
        return None;
    }
    state.pools.get(pool as usize)?.as_ref()?;
    let span = state
        .spans
        .range(..=at)
        .next_back()
        .filter(|&(&base, &len)| at < base + len)
        .map_or((0, 0), |(&base, &len)| (base, len));
    Some(Home { pool, span })
}

#[cfg(feature = "diagnostics")]
pub(crate) fn pools() -> Vec<(usize, u64, bool, u64, u64)> {
    let Some(um) = get() else {
        return Vec::new();
    };
    let state = um.state();
    let mut shown = vec![(0u64, 0u64); state.pools.len()];
    for &(len, pool) in state.views.values() {
        if let Some(s) = shown.get_mut(pool as usize) {
            s.0 += 1;
            s.1 += len as u64;
        }
    }
    state
        .pools
        .iter()
        .enumerate()
        .filter_map(|(id, pool)| {
            let pool = pool.as_ref()?;
            Some((id, pool.bytes, pool.dead, shown[id].0, shown[id].1))
        })
        .collect()
}

pub(crate) fn blind(start: usize, end: usize) -> bool {
    let (start, end) = (start.max(SPACE.0), end.min(SPACE.1));
    start < end && marked(&SHOWN, start, end - start).any(|shown| shown)
}

fn covered(state: &State, start: usize, end: usize) -> bool {
    if start < SPACE.0 || end > SPACE.1 || state.views.is_empty() {
        return false;
    }
    let mut at = start;
    while at < end {
        match state.spans.range(..=at).next_back() {
            Some((&base, &len)) if at < base + len => at = base + len,
            _ => return false,
        }
    }
    true
}

pub(crate) fn reach(at: u64) -> u64 {
    let Some(um) = get() else {
        return 0;
    };
    let state = um.state();
    if state.mirrors.is_empty() {
        return 0;
    }
    let mut end = at as usize;
    while let Some((&base, &len)) = state.spans.range(..=end).next_back() {
        if end >= base + len {
            break;
        }
        end = base + len;
    }
    if end as u64 > at { end as u64 } else { 0 }
}

pub fn refuse() {
    let Some(um) = get() else {
        return;
    };
    let mut state = um.state();
    REFUSED.store(true, Ordering::Release);
    if !state.refused {
        state.refused = true;
        tracing::warn!(
            "unified memory: title memory the driver could not back; what is asked for from here on is shown to the card as zeros"
        );
    }
}

pub(crate) fn piece_end(start: u64) -> u64 {
    let base = SPACE.0 + (start as usize).saturating_sub(SPACE.0) / STRIDE * STRIDE;
    (base + CHUNK).min(SPACE.1) as u64
}

fn mirror(state: &mut State, chunk: usize) -> Option<()> {
    let first = state.mirrors.last_key_value().map_or(0, |(&n, _)| n + 1);
    for n in first..=chunk {
        mirror_piece(state, n)?;
    }
    state.mirrors.contains_key(&chunk).then_some(())
}

fn mirror_piece(state: &mut State, chunk: usize) -> Option<()> {
    use windows::core::Interface;
    if state.mirrors.contains_key(&chunk) {
        return Some(());
    }
    let base = SPACE.0 + chunk * STRIDE;
    let bytes = CHUNK.min(SPACE.1 - base);
    let host = crate::host::host()?;
    let opened = crate::inplace::open(&host.device, base, bytes).and_then(|heap| {
        crate::inplace::place(&host.device, &heap, 0, bytes as u64).map(|buffer| (heap, buffer))
    });
    match opened {
        Ok((heap, buffer)) => {
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            crate::host::name(&buffer, || {
                format!("title memory unified {base:#x}+{bytes:#x}")
            });
            tracing::info!(
                base = format_args!("{base:#x}"),
                mb = bytes >> 20,
                gpu = format_args!("{gpu:#x}"),
                "unified memory: the card reads and writes title memory where the title has it"
            );
            STATS[4].fetch_add(1, Ordering::Relaxed);
            if let Some(shown) = MIRROR_GPU.get(chunk) {
                MIRROR_HEAP[chunk].store(heap.as_raw() as usize, Ordering::Release);
                MIRROR_BUFFER[chunk].store(buffer.as_raw() as usize, Ordering::Release);
                shown.store(gpu, Ordering::Release);
                MIRRORED.fetch_or(1 << chunk, Ordering::Release);
            }
            records_mirrored(chunk, &buffer, bytes as u64);
            state.mirrors.insert(chunk, (heap, buffer, gpu));
            Some(())
        }
        Err(error) => {
            tracing::warn!(%error, base = format_args!("{base:#x}"), "unified memory: the title's addresses not opened on the card; it is shown zeros there");
            STATS[5].fetch_add(1, Ordering::Relaxed);
            state.refused = true;
            REFUSED.store(true, Ordering::Release);
            None
        }
    }
}

pub(crate) fn phase_buffer(heap: &ID3D12Heap, steps: u64) -> Option<ID3D12Resource> {
    use windows::core::Interface;
    let um = get()?;
    let mut state = um.state();
    let key = (heap.as_raw() as usize, steps);
    if let Some(buffer) = state.phases.get(&key) {
        return Some(buffer.clone());
    }
    let bytes = unsafe { heap.GetDesc() }.SizeInBytes;
    let offset = steps * K64 as u64;
    if offset >= bytes {
        return None;
    }
    let host = crate::host::host()?;
    match crate::inplace::place(&host.device, heap, offset, bytes - offset) {
        Ok(buffer) => {
            crate::host::name(&buffer, || {
                format!("title memory unified, {steps} steps in")
            });
            state.phases.insert(key, buffer.clone());
            Some(buffer)
        }
        Err(error) => {
            tracing::warn!(%error, steps, "unified memory: no buffer further into the title's addresses on the card; the view is refused");
            None
        }
    }
}

pub(crate) fn placeable(start: u64, len: u64) -> bool {
    !cpu_ask(start, len, "placed copy range")
        && !REFUSED.load(Ordering::Acquire)
        && covers(start, len)
}

fn mirrored(chunk: usize) -> Option<(ID3D12Heap, ID3D12Resource, u64)> {
    use windows::core::Interface;
    let gpu = MIRROR_GPU.get(chunk)?.load(Ordering::Acquire);
    let heap = MIRROR_HEAP[chunk].load(Ordering::Acquire) as *mut c_void;
    let buffer = MIRROR_BUFFER[chunk].load(Ordering::Acquire) as *mut c_void;
    if gpu == 0 || heap.is_null() || buffer.is_null() {
        return None;
    }
    let heap = unsafe { ID3D12Heap::from_raw_borrowed(&heap) }?.clone();
    let buffer = unsafe { ID3D12Resource::from_raw_borrowed(&buffer) }?.clone();
    Some((heap, buffer, gpu))
}

pub(crate) fn place_for(start: u64, len: u64, window: bool) -> Option<Placed> {
    if cpu_ask(start, len, "placed buffer") {
        return None;
    }
    if !REFUSED.load(Ordering::Acquire) && covers(start, len) {
        let chunk = (start as usize - SPACE.0) / STRIDE;
        let base = SPACE.0 + chunk * STRIDE;
        if start + len.max(1) <= (base + CHUNK.min(SPACE.1 - base)) as u64
            && let Some((heap, buffer, gpu)) = mirrored(chunk)
        {
            let bias = start - base as u64;
            crate::inplace::counted(window, len);
            STATS[6].fetch_add(1, Ordering::Relaxed);
            return Some(Placed {
                buffer,
                heap,
                gpu: gpu + bias,
                bias,
            });
        }
    }
    let um = get()?;
    let mut state = um.state();
    if state.refused {
        return None;
    }
    if !covered(&state, start as usize, (start + len.max(1)) as usize) {
        if len >= K64 as u64 {
            let n = STATS[7].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 32 || n.is_power_of_two() {
                let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
                unsafe { mem::VirtualQuery(start as *const c_void, &mut info, size_of_val(&info)) };
                tracing::info!(
                    start = format_args!("{start:#x}"),
                    len,
                    window,
                    allocation = format_args!("{:p}", info.AllocationBase),
                    region = format_args!("{:p}+{:#x}", info.BaseAddress, info.RegionSize),
                    kind = format_args!(
                        "{:#x}/{:#x}/{:#x}",
                        info.State, info.Type, info.AllocationProtect
                    ),
                    "unified memory: title memory outside the unified stretches"
                );
            }
        }
        return None;
    }
    let chunk = (start as usize - SPACE.0) / STRIDE;
    let base = SPACE.0 + chunk * STRIDE;
    let bytes = CHUNK.min(SPACE.1 - base);
    if start + len.max(1) > (base + bytes) as u64 {
        let n = STATS[7].fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 32 || n.is_power_of_two() {
            tracing::info!(
                start = format_args!("{start:#x}"),
                len,
                window,
                "unified memory: a range longer than the card takes in one piece"
            );
        }
        return None;
    }
    mirror(&mut state, chunk)?;
    let (heap, buffer, gpu) = state.mirrors.get(&chunk)?;
    let bias = start - base as u64;
    crate::inplace::counted(window, len);
    STATS[6].fetch_add(1, Ordering::Relaxed);
    Some(Placed {
        buffer: buffer.clone(),
        heap: heap.clone(),
        gpu: gpu + bias,
        bias,
    })
}

pub(crate) fn panel_counts() -> (u64, u64, u64) {
    (
        STATS[0].load(Ordering::Relaxed),
        STATS[6].load(Ordering::Relaxed),
        STATS[7].load(Ordering::Relaxed),
    )
}

pub(crate) fn line() -> Option<String> {
    get()?;
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 10_000
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return None;
    }
    cpu_reservation::report();
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    let (pools, views) = {
        let state = get()?.state();
        (state.pools.iter().flatten().count(), state.views.len())
    };
    let [skipped, partial, misses, read] = [0u64; 4];
    if let Some(line) = lazy::line() {
        tracing::info!("{line}");
    }
    Some(format!(
        "unified memory: {} MB of title memory, in {pools} pools shown at {views} places; {} maps, {} unmaps; on the card {} ({} refused); {} title buffers and windows in place, {} of 64 KiB or more left to copies; {} MiB streamed from VRAM; texture versions: {} MiB skipped, {} MiB read, {partial} partial updates, {misses} audit misses",
        s[0] >> 20,
        s[2],
        s[3],
        s[4],
        s[5],
        s[6],
        s[7],
        VRAM_READ.load(Ordering::Relaxed) >> 20,
        skipped >> 20,
        read >> 20
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_reads_need_a_fully_mapped_or_windowed_cached_range() {
        // A lazy range is never read in place unless the whole of it lies in
        // one window (where the direct path reads the window, not the title
        // address).
        assert!(direct_cached_allowed(false, false));
        assert!(direct_cached_allowed(true, true));
        assert!(!direct_cached_allowed(true, false));
    }
}
