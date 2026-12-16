//! Host copies of the title's textures beside the statements that fill
//! them (`crate::texevents`, `crate::mips`): what the host GPU writes into
//! them by a copy or resolve ([`host_written`]), the copy that brings a
//! view the title placed in another format up to date with the texture the
//! host writes in its memory ([`alias`]), and the detiling the statements
//! use ([`detile_into`]).
//!
//! A texture the title fills gets its bytes only at a statement of the
//! title's or a copy on the card; until the first, its host copy holds
//! zeros. Nothing reads title memory at a use. Diagnostics count a use of
//! such a texture that neither has reached ([`used`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::host::{HostList, host};
use crate::object::This;

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// `LARP_ALIAS_DIRECT` (default on; set `0` to disable): copy compatible
/// aliased textures directly GPU-to-GPU via `CopyResource` instead of staging
/// through an intermediate buffer (half the VRAM bandwidth, zero staging
/// allocation, zero staging barriers).
fn alias_direct_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var("LARP_ALIAS_DIRECT")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"));
        tracing::info!(on, "alias copies: direct texture-to-texture CopyResource (LARP_ALIAS_DIRECT)");
        on
    })
}

/// Counts of direct vs staged alias copies for diagnostics.
static ALIAS_DIRECT_HITS: AtomicU64 = AtomicU64::new(0);
static ALIAS_STAGED_HITS: AtomicU64 = AtomicU64::new(0);

/// Returns a typeless format-family tag for DXGI formats that D3D12 allows
/// direct `CopyResource` between (same family => bit-compatible direct copy).
fn dxgi_typeless_family(f: DXGI_FORMAT) -> Option<u8> {
    match f {
        DXGI_FORMAT_R32G32B32A32_TYPELESS
        | DXGI_FORMAT_R32G32B32A32_FLOAT
        | DXGI_FORMAT_R32G32B32A32_UINT
        | DXGI_FORMAT_R32G32B32A32_SINT => Some(1),
        DXGI_FORMAT_R32G32B32_TYPELESS
        | DXGI_FORMAT_R32G32B32_FLOAT
        | DXGI_FORMAT_R32G32B32_UINT
        | DXGI_FORMAT_R32G32B32_SINT => Some(2),
        DXGI_FORMAT_R16G16B16A16_TYPELESS
        | DXGI_FORMAT_R16G16B16A16_FLOAT
        | DXGI_FORMAT_R16G16B16A16_UNORM
        | DXGI_FORMAT_R16G16B16A16_UINT
        | DXGI_FORMAT_R16G16B16A16_SNORM
        | DXGI_FORMAT_R16G16B16A16_SINT => Some(3),
        DXGI_FORMAT_R32G32_TYPELESS
        | DXGI_FORMAT_R32G32_FLOAT
        | DXGI_FORMAT_R32G32_UINT
        | DXGI_FORMAT_R32G32_SINT => Some(4),
        DXGI_FORMAT_R10G10B10A2_TYPELESS
        | DXGI_FORMAT_R10G10B10A2_UNORM
        | DXGI_FORMAT_R10G10B10A2_UINT => Some(5),
        DXGI_FORMAT_R8G8B8A8_TYPELESS
        | DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        | DXGI_FORMAT_R8G8B8A8_UINT
        | DXGI_FORMAT_R8G8B8A8_SNORM
        | DXGI_FORMAT_R8G8B8A8_SINT => Some(6),
        DXGI_FORMAT_R16G16_TYPELESS
        | DXGI_FORMAT_R16G16_FLOAT
        | DXGI_FORMAT_R16G16_UNORM
        | DXGI_FORMAT_R16G16_UINT
        | DXGI_FORMAT_R16G16_SNORM
        | DXGI_FORMAT_R16G16_SINT => Some(7),
        DXGI_FORMAT_R32_TYPELESS
        | DXGI_FORMAT_D32_FLOAT
        | DXGI_FORMAT_R32_FLOAT
        | DXGI_FORMAT_R32_UINT
        | DXGI_FORMAT_R32_SINT => Some(8),
        DXGI_FORMAT_R8G8_TYPELESS
        | DXGI_FORMAT_R8G8_UNORM
        | DXGI_FORMAT_R8G8_UINT
        | DXGI_FORMAT_R8G8_SNORM
        | DXGI_FORMAT_R8G8_SINT => Some(9),
        DXGI_FORMAT_R16_TYPELESS
        | DXGI_FORMAT_R16_FLOAT
        | DXGI_FORMAT_D16_UNORM
        | DXGI_FORMAT_R16_UNORM
        | DXGI_FORMAT_R16_UINT
        | DXGI_FORMAT_R16_SNORM
        | DXGI_FORMAT_R16_SINT => Some(10),
        DXGI_FORMAT_R8_TYPELESS
        | DXGI_FORMAT_R8_UNORM
        | DXGI_FORMAT_R8_UINT
        | DXGI_FORMAT_R8_SNORM
        | DXGI_FORMAT_R8_SINT => Some(11),
        DXGI_FORMAT_B8G8R8A8_TYPELESS
        | DXGI_FORMAT_B8G8R8A8_UNORM
        | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => Some(12),
        DXGI_FORMAT_BC1_TYPELESS | DXGI_FORMAT_BC1_UNORM | DXGI_FORMAT_BC1_UNORM_SRGB => Some(13),
        DXGI_FORMAT_BC2_TYPELESS | DXGI_FORMAT_BC2_UNORM | DXGI_FORMAT_BC2_UNORM_SRGB => Some(14),
        DXGI_FORMAT_BC3_TYPELESS | DXGI_FORMAT_BC3_UNORM | DXGI_FORMAT_BC3_UNORM_SRGB => Some(15),
        DXGI_FORMAT_BC4_TYPELESS | DXGI_FORMAT_BC4_UNORM | DXGI_FORMAT_BC4_SNORM => Some(16),
        DXGI_FORMAT_BC5_TYPELESS | DXGI_FORMAT_BC5_UNORM | DXGI_FORMAT_BC5_SNORM => Some(17),
        DXGI_FORMAT_BC6H_TYPELESS | DXGI_FORMAT_BC6H_UF16 | DXGI_FORMAT_BC6H_SF16 => Some(18),
        DXGI_FORMAT_BC7_TYPELESS | DXGI_FORMAT_BC7_UNORM | DXGI_FORMAT_BC7_UNORM_SRGB => Some(19),
        _ => None,
    }
}

/// Whether `from` and `to` can be copied directly via `CopyResource` in D3D12.
fn direct_copy_compatible(a: &D3D12_RESOURCE_DESC, b: &D3D12_RESOURCE_DESC) -> bool {
    a.Dimension == b.Dimension
        && a.Width == b.Width
        && a.Height == b.Height
        && a.DepthOrArraySize == b.DepthOrArraySize
        && a.MipLevels == b.MipLevels
        && a.SampleDesc.Count == b.SampleDesc.Count
        && a.SampleDesc.Quality == b.SampleDesc.Quality
        && (a.Format == b.Format
            || dxgi_typeless_family(a.Format)
                .is_some_and(|fa| dxgi_typeless_family(b.Format) == Some(fa)))
}

enum AliasPlan {
    /// Direct GPU-to-GPU `CopyResource(to, from)` (same dimensions & typeless family).
    Direct,
    /// Staged copy through a device-local buffer for cross-family format casts.
    Through(Through),
}

/// The buffer a texture the host writes is copied through into the texture
/// of a view the title placed in its memory in another format
/// ([`alias`]): every level of every layer as each of the two formats lays
/// it out for a copy (the same bytes: the texels are as wide), the written
/// texture's layout first.
struct Through {
    buffer: ID3D12Resource,
    parts: Vec<(
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    )>,
}

/// The most levels times layers [`alias`] copies (a cube of nine levels).
const ALIAS_PARTS: u32 = 54;

// SAFETY: a device-local buffer only lists record copies with.
unsafe impl Send for Through {}
// SAFETY: as above.
unsafe impl Sync for Through {}

/// The copy plans of [`alias`], by the placed view's texture.
static THROUGH: Mutex<Option<HashMap<usize, Arc<AliasPlan>>>> = Mutex::new(None);

/// Brings `placed`, the texture of a view the title placed in the memory
/// of `source` in another format (`crate::resource::alias_of`), up to date
/// with what the host wrote to `source`: the texels of every level and
/// layer are copied as they are, through a buffer (the host copies between
/// two formats of one texel width in no other way). Recorded the first time
/// the list reads the view
/// and again whenever the list used `source` in another way since (wrote
/// it).
/// False if the copy cannot be made: the view shows what `placed`'s own
/// host copy holds.
pub(crate) fn alias(list: &HostList, placed: This, source: This) -> bool {
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    let (Some(to), Some(from)) = (
        crate::resource::host_resource(placed),
        crate::resource::host_resource(source),
    ) else {
        return false;
    };
    let Some(host) = host() else { return false };
    let plan = {
        let mut map = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(HashMap::new);
        match map.get(&(placed as usize)) {
            Some(plan) => plan.clone(),
            None => {
                // SAFETY: live textures.
                let (of_from, of_to) = unsafe { (from.GetDesc(), to.GetDesc()) };
                if alias_direct_enabled() && direct_copy_compatible(&of_from, &of_to) {
                    tracing::debug!(
                        view = ?placed,
                        texture = ?source,
                        width = of_from.Width,
                        height = of_from.Height,
                        written_as = of_from.Format.0,
                        read_as = of_to.Format.0,
                        "alias copies: using direct CopyResource (LARP_ALIAS_DIRECT)"
                    );
                    let plan = Arc::new(AliasPlan::Direct);
                    map.insert(placed as usize, plan.clone());
                    plan
                } else {
                    // Levels times layers (a volume's slices are one part).
                    let count = |d: &D3D12_RESOURCE_DESC| {
                        let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                            1
                        } else {
                            u32::from(d.DepthOrArraySize)
                        };
                        u32::from(d.MipLevels) * layers
                    };
                    let parts = count(&of_from);
                    if parts == 0 || parts > ALIAS_PARTS || parts != count(&of_to) {
                        return false;
                    }
                    let mut rows = [(); 2]
                        .map(|()| vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); parts as usize]);
                    let mut bytes = [0u64; 2];
                    // SAFETY: plain queries; the out pointers are ours and
                    // hold `parts` layouts each.
                    unsafe {
                        host.device.GetCopyableFootprints(
                            &of_from,
                            0,
                            parts,
                            0,
                            Some(rows[0].as_mut_ptr()),
                            None,
                            None,
                            Some(&mut bytes[0]),
                        );
                        host.device.GetCopyableFootprints(
                            &of_to,
                            0,
                            parts,
                            0,
                            Some(rows[1].as_mut_ptr()),
                            None,
                            None,
                            Some(&mut bytes[1]),
                        );
                    }
                    let alike = rows[0].iter().zip(&rows[1]).all(|(a, b)| {
                        let (fa, fb) = (a.Footprint, b.Footprint);
                        a.Offset == b.Offset
                            && (fa.Width, fa.Height, fa.Depth, fa.RowPitch)
                                == (fb.Width, fb.Height, fb.Depth, fb.RowPitch)
                    });
                    if bytes[0] == 0 || bytes[0] != bytes[1] || !alike {
                        return false;
                    }
                    let Some(buffer) = host.uav_buffer(crate::hostmem::Pool::Textures, bytes[0]) else {
                        return false;
                    };
                    crate::host::name(&buffer, || {
                        format!(
                            "alias copy {}x{} f{} to f{}",
                            of_from.Width, of_from.Height, of_from.Format.0, of_to.Format.0
                        )
                    });
                    tracing::debug!(
                        view = ?placed,
                        texture = ?source,
                        width = of_from.Width,
                        height = of_from.Height,
                        parts,
                        written_as = of_from.Format.0,
                        read_as = of_to.Format.0,
                        "alias copies: a view placed in the memory of a texture the host writes, in another format, is read from that texture by a copy on the host"
                    );
                    let [of_written, of_read] = rows;
                    let plan = Arc::new(AliasPlan::Through(Through {
                        buffer,
                        parts: of_written.into_iter().zip(of_read).collect(),
                    }));
                    map.insert(placed as usize, plan.clone());
                    plan
                }
            }
        }
    };
    let keep_srv = crate::barriers::keep_srv_layout();
    let source_copy = crate::resource::host_side(source).map(|(copy, _)| copy);
    // Fast path: when `placed` was already copied in this list and `source`
    // has not been written since, return without taking the `entries` lock or
    // building brackets.
    if !list.needs_alias_copy(placed as usize, source_copy.as_ref()) {
        return true;
    }
    // Bracket `source` to `LAYOUT_COPY_SOURCE` around the read when
    // `LARP_KEEP_SRV_LAYOUT=1` preserves `LAYOUT_SHADER_RESOURCE`. Check this
    // before mutating `first_use` / `uses` so a skipped copy is never treated
    // as up to date by later draws in the same list.
    let (to_copy, back_from_copy, source_is_dsr) = if let Some(copy) = &source_copy {
        match crate::barriers::bracket_in_list(list, copy, crate::barriers::ACCESS_COPY_SOURCE) {
            Some(triple) => triple,
            None => return false,
        }
    } else {
        (Vec::new(), Vec::new(), false)
    };
    let first = list.first_use(placed as usize);
    // Copied at the list's first use of the view and again after a write
    // of the source in the list (its last use is then another than this
    // read). The copy stands where the title reads the view: the source in
    // a layout shaders read it in, which holds a copy's read
    // (`crate::barriers`); the view's own texture is one the title does
    // not track, in the common layout, which holds the copy's write.
    let written = source_copy.as_ref().is_some_and(|copy| {
        const DEPTH_READ: u32 = 0x20;
        const SHADER_READ: u32 = 0x40 | 0x80;
        let state = if keep_srv && copy.rest().is_none() {
            if source_is_dsr { DEPTH_READ } else { SHADER_READ }
        } else {
            COPY_SOURCE
        };
        list.uses(source, copy, state)
    });
    if !first && !written {
        return true;
    }
    crate::list::uses(list, placed, COPY_DEST);
    let through = match plan.as_ref() {
        AliasPlan::Direct => {
            ALIAS_DIRECT_HITS.fetch_add(1, Ordering::Relaxed);
            crate::formatviews::add(crate::formatviews::N::Copies, 1);
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("direct alias copy of {source:?} into {placed:?}"));
            // SAFETY: an open list and live compatible resources (`from` is
            // bracketed to COPY_SOURCE when needed, `to` is in COMMON / COPY_DEST).
            unsafe {
                crate::barriers::record_textures(&list.list, &to_copy);
                list.list.CopyResource(to, from);
                crate::barriers::record_textures(&list.list, &back_from_copy);
            }
            return true;
        }
        AliasPlan::Through(through) => {
            ALIAS_STAGED_HITS.fetch_add(1, Ordering::Relaxed);
            through
        }
    };
    let part = |texture: &ID3D12Resource, index: usize| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index as u32,
        },
    };
    let rows = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(&through.buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, read, written) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    crate::formatviews::add(crate::formatviews::N::Copies, 1);
    #[cfg(feature = "diagnostics")]
    list.note_op(|| format!("alias copy of {source:?} into {placed:?}"));
    // The timing run's slowest programs: what this copy moves.
    #[cfg(feature = "diagnostics")]
    if crate::host::timing_run()
        && let Some(key) = crate::copystat::where_wanted("alias copy")
    {
        let side = |t: &ID3D12Resource| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!(
                "{}x{}x{} mips {} f{} {}",
                d.Width,
                d.Height,
                d.DepthOrArraySize,
                d.MipLevels,
                d.Format.0,
                crate::host::heap_kind(t)
            )
        };
        // SAFETY: a live buffer.
        let bytes = unsafe { through.buffer.GetDesc() }.Width;
        crate::copystat::where_note(
            key,
            format!(
                "from {source:?} ({}) through a buffer of {bytes:#x} bytes ({}) into {placed:?} ({}): two texture copies \
                 of {} parts, {}",
                side(from),
                crate::host::heap_kind(&through.buffer),
                side(to),
                through.parts.len(),
                if first { "the list's first read of the view" } else { "the source was used another way since the last copy" }
            ),
        );
    }
    // SAFETY: an open list and live resources; the buffer is as big as
    // the footprints and rests in the common state between copies.
    unsafe {
        crate::barriers::record_textures(&list.list, &to_copy);
        list.list
            .ResourceBarrier(&[crate::host::transition(&through.buffer, common, written)]);
        for (index, (of_written, _)) in through.parts.iter().enumerate() {
            list.list
                .CopyTextureRegion(&rows(of_written), 0, 0, 0, &part(from, index), None);
        }
        crate::barriers::record_textures(&list.list, &back_from_copy);
        list.list
            .ResourceBarrier(&[crate::host::transition(&through.buffer, written, read)]);
        for (index, (_, of_read)) in through.parts.iter().enumerate() {
            list.list
                .CopyTextureRegion(&part(to, index), 0, 0, 0, &rows(of_read), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(&through.buffer, read, common)]);
    }
    list.keep(&through.buffer);
    true
}

/// A level and layer of a title texture the host copied into and the same
/// level and layer of the texture of a view placed over it, each with its
/// rows in the buffer [`twin_copy`] copies through: (written subresource,
/// its rows, view subresource, its rows).
type TwinPart = (
    u32,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    u32,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
);

/// The buffer [`twin_copy`] copies through, with the two host copies it was
/// made for (their addresses) and every level and layer of the view's.
struct Twin {
    from: usize,
    to: usize,
    buffer: ID3D12Resource,
    parts: Vec<TwinPart>,
}

// SAFETY: a device-local buffer only lists record copies with.
unsafe impl Send for Twin {}
// SAFETY: as above.
unsafe impl Sync for Twin {}

/// The copy buffers of [`twin_copy`], by the placed view's texture.
static TWINS: Mutex<Option<HashMap<usize, Arc<Twin>>>> = Mutex::new(None);

/// `list` has just copied into subresource `source_sub` (`None`: every one)
/// of title texture `source`: the same goes into `placed`, the texture of a
/// view of `levels` levels the title placed over it, laid out alike
/// (`crate::resource::placed_twins`, `LARP_PLACED_COPIED`), through a
/// buffer, since the two may be of two block formats. Ported from
/// Valhalla-xmem (`VICTORY_PLACED_COPIED`, commit 8f5937b).
pub(crate) fn twin_copy(
    list: &HostList,
    placed: This,
    levels: u32,
    source: This,
    source_sub: Option<u32>,
) -> bool {
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    let first = !host_wrote(placed as usize);
    if first {
        // Mark it before its host copy may be made: an evented host copy
        // would otherwise queue a fill from title memory that could land
        // after the copy.
        host_written_view(placed);
    }
    let (Some(to), Some(from)) = (
        crate::resource::host_resource(placed),
        crate::resource::host_resource(source),
    ) else {
        return false;
    };
    let Some(host) = host() else { return false };
    use windows::core::Interface;
    let (to_key, from_key) = (to.as_raw() as usize, from.as_raw() as usize);
    let kept = {
        let map = TWINS.lock().unwrap_or_else(|e| e.into_inner());
        map.as_ref()
            .and_then(|map| map.get(&(placed as usize)))
            .filter(|twin| twin.from == from_key && twin.to == to_key)
            .cloned()
    };
    let (twin, made) = match kept {
        Some(twin) => (twin, false),
        None => {
            let Some(twin) = twin_parts(host, placed, source, from, to, levels) else {
                return false;
            };
            let twin = Arc::new(twin);
            TWINS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(HashMap::new)
                .insert(placed as usize, twin.clone());
            (twin, true)
        }
    };
    let parts: Vec<&TwinPart> = match source_sub {
        Some(sub) if !first && !made => match twin.parts.iter().find(|part| part.0 == sub) {
            Some(part) => vec![part],
            // A level the view does not show.
            None => return false,
        },
        _ => twin.parts.iter().collect(),
    };
    crate::list::uses(list, source, COPY_SOURCE);
    crate::list::uses(list, placed, COPY_DEST);
    let part = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index,
        },
    };
    let rows = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(&twin.buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, read, written) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    #[cfg(feature = "diagnostics")]
    list.note_op(|| {
        format!(
            "twin copy of {source:?} subresource {source_sub:?} into {placed:?} ({} parts)",
            parts.len()
        )
    });
    // SAFETY: an open list and live resources in the states set above; the
    // buffer holds every part's rows and rests in the common state between
    // copies, as in `alias`.
    unsafe {
        list.list
            .ResourceBarrier(&[crate::host::transition(&twin.buffer, common, written)]);
        for &&(from_sub, ref of_written, _, _) in &parts {
            list.list
                .CopyTextureRegion(&rows(of_written), 0, 0, 0, &part(from, from_sub), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(&twin.buffer, written, read)]);
        for &&(_, _, to_sub, ref of_read) in &parts {
            list.list
                .CopyTextureRegion(&part(to, to_sub), 0, 0, 0, &rows(of_read), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(&twin.buffer, read, common)]);
    }
    list.keep(&twin.buffer);
    let _ = made;
    // The levels this wrote into the view are the host's own from now on.
    for &&(_, _, to_sub, _) in &parts {
        crate::texture::note_gpu_written(placed, Some(to_sub));
        crate::texture::note_list_gpu_written(list, placed, Some(to_sub));
    }
    true
}

/// The parts and the buffer of [`twin_copy`] for host copies `from` (of
/// title texture `source`) and `to` (of `placed`, a view of `levels`
/// levels): the same dimension and layers, `to` whole and of no more levels
/// than `from`, and each pair of parts laid out alike. `None` if not.
fn twin_parts(
    host: &crate::host::Host,
    placed: This,
    source: This,
    from: &ID3D12Resource,
    to: &ID3D12Resource,
    levels: u32,
) -> Option<Twin> {
    use windows::core::Interface;
    // SAFETY: live textures.
    let (of_from, of_to) = unsafe { (from.GetDesc(), to.GetDesc()) };
    // (A volume's slices are one part.)
    let layers = |d: &D3D12_RESOURCE_DESC| {
        if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
            1
        } else {
            u32::from(d.DepthOrArraySize)
        }
    };
    let (from_levels, to_levels) = (u32::from(of_from.MipLevels), u32::from(of_to.MipLevels));
    let parts = to_levels * layers(&of_to);
    if of_from.Dimension != of_to.Dimension
        || layers(&of_from) != layers(&of_to)
        || to_levels != levels
        || to_levels > from_levels
        || parts == 0
        || parts > ALIAS_PARTS
    {
        return None;
    }
    // Each pair laid out apart, at the placement alignment, so the two
    // chains need not line up as wholes.
    let mut pairs = Vec::with_capacity(parts as usize);
    let mut offset = 0u64;
    for layer in 0..layers(&of_to) {
        for level in 0..to_levels {
            let (from_sub, to_sub) = (layer * from_levels + level, layer * to_levels + level);
            let mut rows = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 2];
            let mut bytes = [0u64; 2];
            // SAFETY: plain queries; the out pointers are ours and hold one
            // layout each.
            unsafe {
                host.device.GetCopyableFootprints(
                    &of_from,
                    from_sub,
                    1,
                    0,
                    Some(&mut rows[0]),
                    None,
                    None,
                    Some(&mut bytes[0]),
                );
                host.device.GetCopyableFootprints(
                    &of_to,
                    to_sub,
                    1,
                    0,
                    Some(&mut rows[1]),
                    None,
                    None,
                    Some(&mut bytes[1]),
                );
            }
            let (fa, fb) = (rows[0].Footprint, rows[1].Footprint);
            if bytes[0] == 0
                || bytes[0] != bytes[1]
                || (fa.Width, fa.Height, fa.Depth, fa.RowPitch)
                    != (fb.Width, fb.Height, fb.Depth, fb.RowPitch)
            {
                return None;
            }
            rows[0].Offset = offset;
            rows[1].Offset = offset;
            pairs.push((from_sub, rows[0], to_sub, rows[1]));
            offset = offset
                .checked_add(bytes[0])?
                .next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT));
        }
    }
    let buffer = host.uav_buffer(crate::hostmem::Pool::Textures, offset)?;
    crate::host::name(&buffer, || {
        format!(
            "twin copy {}x{} f{} to f{}",
            of_from.Width, of_from.Height, of_from.Format.0, of_to.Format.0
        )
    });
    tracing::info!(
        view = ?placed,
        texture = ?source,
        width = of_from.Width,
        height = of_from.Height,
        parts,
        written_levels = from_levels,
        written_as = of_from.Format.0,
        read_as = of_to.Format.0,
        "a view placed over a texture the host copies into: the copies go into its texture too (LARP_PLACED_COPIED)"
    );
    Some(Twin {
        from: from.as_raw() as usize,
        to: to.as_raw() as usize,
        buffer,
        parts: pairs,
    })
}

/// `view`, the texture of a view the title placed over a texture the host
/// copied into, holds that texture's levels now ([`twin_copy`]): it counts
/// as written by the host ([`host_wrote`]), so nothing fills it from title
/// memory again.
pub(crate) fn host_written_view(view: This) {
    crate::resource::note_host_written(view);
}

/// A host copy or resolve writes `resource`: its contents are on the host,
/// not in title memory, which stays as it was (a flag on the resource,
/// `crate::resource::host_wrote`).
pub(crate) fn host_written(resource: This) {
    host_written_sub(resource, None);
}

/// [`host_written`] for subresource `sub` (`None`: every one). The host
/// copy's [`GpuWritten`] bits record which subresources lists' copies and
/// resolves wrote, for uploads from title memory that wait for a
/// submission (`LARP_KEEP_GPU_WRITTEN`).
pub(crate) fn host_written_sub(resource: This, sub: Option<u32>) {
    let new = crate::resource::note_host_written(resource);
    note_gpu_written(resource, sub);
    // Diagnostics: where its title memory is, for placed views
    // the title reads that memory through ([`placed_in_host_written`]).
    if new && let Some((at, desc)) = crate::resource::texture_memory(resource) {
        // SAFETY: 56 bytes in the description's layout.
        let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
        let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
        if !at.is_null() && bytes > 0 {
            HOST_WRITTEN_AT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(at as u64, (bytes, words[4], words[6], words[7], words[8], resource as usize));
        }
    }
}

/// `LARP_KEEP_GPU_WRITTEN` (on; `0` turns it off), ported from Valhalla-xmem
/// (`VICTORY_KEEP_GPU_WRITTEN`, commit 3535430): an upload from title
/// memory leaves out the levels the host GPU copied into.
pub(crate) fn keep_gpu_written() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::enabled_by_default("LARP_KEEP_GPU_WRITTEN");
        tracing::info!(
            on,
            "uploads over textures the host GPU wrote since they were asked for are left out (LARP_KEEP_GPU_WRITTEN)"
        );
        on
    })
}

/// What lists' copies and resolves write of a host copy on the host GPU, a
/// bit for each subresource: title memory never has those bytes (on the
/// console the GPU wrote that memory itself), so an upload from title
/// memory over them puts back whatever the memory held before.
///
/// Ported from Valhalla-xmem's `GpuWritten`. The target's event uploads
/// still skip a whole texture the host wrote as before, and now leave out
/// the subresources submitted lists copied into (`crate::texevents`
/// `feed_made`) when `LARP_KEEP_GPU_WRITTEN` is on.
pub(crate) struct GpuWritten {
    /// The subresources recorded copies and resolves write.
    recorded: std::sync::atomic::AtomicU64,
    /// Those of them whose lists were submitted.
    submitted: std::sync::atomic::AtomicU64,
    /// The first level from which on `recorded` has every level of every
    /// layer; `levels`: none.
    whole_from: std::sync::atomic::AtomicU32,
    /// The levels of a layer and the layers (a volume's slices are one).
    levels: u32,
    layers: u32,
}

impl GpuWritten {
    /// Of a host texture described by `d`, with nothing written.
    pub(crate) fn of(d: &D3D12_RESOURCE_DESC) -> GpuWritten {
        let levels = u32::from(d.MipLevels).max(1);
        GpuWritten {
            recorded: Default::default(),
            submitted: Default::default(),
            whole_from: std::sync::atomic::AtomicU32::new(levels),
            levels,
            layers: if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
                1
            } else {
                u32::from(d.DepthOrArraySize).max(1)
            },
        }
    }

    /// Every subresource; 0 if there are more than 64.
    fn all(&self) -> u64 {
        match self.levels * self.layers {
            count @ ..=64 => low_bits(count as usize),
            _ => 0,
        }
    }

    /// A list records a copy or resolve into subresource `sub` (`None`:
    /// into every one). Returns the bits to [`GpuWritten::submit`] when
    /// that list is submitted; 0 if there is nothing to keep of it.
    pub(crate) fn record(&self, sub: Option<u32>) -> u64 {
        use std::sync::atomic::Ordering::Relaxed;
        let all = self.all();
        let written = match sub {
            None => all,
            Some(sub) if sub < self.levels * self.layers => {
                all & 1u64.checked_shl(sub).unwrap_or(0)
            }
            // Another plane's (a planar format's second): uploads bring
            // plane 0 only.
            Some(_) => 0,
        };
        if written == 0 {
            return 0;
        }
        let before = self.recorded.fetch_or(written, Relaxed);
        let now = before | written;
        if now != before {
            let mut from = self.levels;
            while from > 0
                && (0..self.layers).all(|a| now & (1 << (a * self.levels + from - 1)) != 0)
            {
                from -= 1;
            }
            self.whole_from.fetch_min(from, Relaxed);
        }
        written
    }

    /// The list that recorded copies or resolves into `written`
    /// ([`GpuWritten::record`]) is submitted.
    pub(crate) fn submit(&self, written: u64) {
        self.submitted
            .fetch_or(written, std::sync::atomic::Ordering::Relaxed);
    }

    /// Of the `count` subresources from `first` on, those that copies and
    /// resolves of submitted lists wrote: a bit each, the first one's bit 0.
    pub(crate) fn submitted_of(&self, first: u32, count: usize) -> u64 {
        let written = self.submitted.load(std::sync::atomic::Ordering::Relaxed);
        written.checked_shr(first).unwrap_or(0) & low_bits(count)
    }

    /// Whether every level from 0 on is recorded written (so no upload of
    /// title memory is needed for the whole texture).
    pub(crate) fn whole(&self) -> bool {
        self.whole_from.load(std::sync::atomic::Ordering::Relaxed) == 0
    }

    /// Whether any subresource is recorded written (some are told apart, so
    /// an upload can leave just those out). False for more than 64
    /// subresources, which are not told apart.
    pub(crate) fn recorded_any(&self) -> bool {
        self.recorded.load(std::sync::atomic::Ordering::Relaxed) != 0
    }

    /// Whether some, but not all, subresources are recorded written: an
    /// upload from title memory still has levels to bring and must leave
    /// out the ones submitted lists wrote ([`GpuWritten::submitted_of`]).
    pub(crate) fn partial(&self) -> bool {
        self.recorded_any() && !self.whole()
    }
}

/// The lowest `count` bits (all 64 from there on).
fn low_bits(count: usize) -> u64 {
    if count >= 64 {
        u64::MAX
    } else {
        (1 << count) - 1
    }
}

/// Notes a copy or resolve into subresource `sub` of `resource` on its host
/// copy [`GpuWritten`], if one is made.
pub(crate) fn note_gpu_written(resource: This, sub: Option<u32>) -> u64 {
    if !keep_gpu_written() {
        return 0;
    }
    let Some(copy) = crate::resource::host_copy_made(resource) else {
        return 0;
    };
    copy.gpu_written.record(sub)
}

/// Copies and resolves lists recorded, by the host list's id: the host copy
/// and the bits to [`GpuWritten::submit`] when that list is submitted.
static LIST_GPU_WRITTEN: Mutex<Option<HashMap<u64, Vec<(Arc<crate::resource::HostTexture>, u64)>>>> = Mutex::new(None);

/// `list` recorded a copy or resolve into subresource `sub` of `resource`
/// on its host copy: keep the bits for its submission.
pub(crate) fn note_list_gpu_written(list: &HostList, resource: This, sub: Option<u32>) {
    if !keep_gpu_written() {
        return;
    }
    let Some(copy) = crate::resource::host_copy_made(resource) else {
        return;
    };
    let written = copy.gpu_written.record(sub);
    if written == 0 {
        return;
    }
    let mut map = LIST_GPU_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    let notes = map.get_or_insert_with(HashMap::new).entry(list.id()).or_default();
    match notes.last_mut() {
        Some((last, mask)) if Arc::ptr_eq(last, &copy) => *mask |= written,
        _ => notes.push((copy, written)),
    }
}

/// Takes what `list` recorded for its submission.
pub(crate) fn take_list_gpu_written(list: &HostList) -> Vec<(Arc<crate::resource::HostTexture>, u64)> {
    let mut map = LIST_GPU_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    map.as_mut().and_then(|map| map.remove(&list.id())).unwrap_or_default()
}

/// The lists' copies and resolves into these host copies are submitted.
pub(crate) fn submit_gpu_written(notes: &[(Arc<crate::resource::HostTexture>, u64)]) {
    for (copy, written) in notes {
        copy.gpu_written.submit(*written);
    }
}

/// A copy or resolve `list` records writes subresource `sub` (`None`:
/// every one) of title texture `resource`, as [`host_written`] and the
/// list's [`GpuWritten`] notes.
pub(crate) fn host_written_list(list: &HostList, resource: This, sub: Option<u32>) {
    match sub {
        None => host_written(resource),
        Some(sub) => host_written_sub(resource, Some(sub)),
    }
    note_list_gpu_written(list, resource, sub);
}

/// The title memory of textures the host copied into, by address: bytes
/// and description words 4, 6, 7 and 8 (width, height, layers and levels,
/// format).
static HOST_WRITTEN_AT: Mutex<std::collections::BTreeMap<u64, (u64, u32, u32, u32, u32, usize)>> =
    Mutex::new(std::collections::BTreeMap::new());

/// A texture the title placed at `address` (description words `desc`) was
/// made: says so (the first 200) if it lies in the memory of a texture the host
/// copied into ([`host_written`]). Its own host copy is not where the copy
/// wrote: the copied texels are on the card in the other texture, and only
/// [`alias`] brings them to this view.
pub(crate) fn placed_in_host_written(address: u64, desc: &[u32; 14]) {
    let hit = {
        let map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
        map.range(..=address)
            .next_back()
            .filter(|(at, d)| address < **at + d.0)
            .map(|(at, d)| (*at, *d))
    };
    if let Some((at, (bytes, width, height, layers_levels, format, _))) = hit {
        static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
            tracing::debug!(
                view_address = format_args!("{address:#x}"),
                view_offset = address - at,
                view_width = desc[4],
                view_height = desc[6],
                view_layers_levels = format_args!("{:#x}", desc[7]),
                view_format = desc[8],
                copied_address = format_args!("{at:#x}"),
                copied_bytes = bytes,
                copied_width = width,
                copied_height = height,
                copied_layers_levels = format_args!("{layers_levels:#x}"),
                copied_format = format,
                "placed textures: a view lies in the memory of a texture the host copied into: its own host copy holds none of what the copy wrote (the first 200)"
            );
        }
    }
}

/// Whether the host GPU wrote `resource` by a copy or resolve
/// ([`host_written`]): its host copy cannot be made again from title
/// memory. `resource` is a live resource.
pub(crate) fn host_wrote(resource: usize) -> bool {
    crate::resource::host_wrote(resource as This)
}

/// The title released a resource.
pub(crate) fn forget(resource: usize) {
    // Its memory may be given to other textures now (one run: most of the
    // lines of `placed_in_host_written` were views in memory a released
    // texture had held).
    HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, d| d.5 != resource);
    let mut through = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(through) = through.as_mut() {
        through.remove(&resource);
    }
}

/// Diagnostics, since the last line and since the start: uses of a texture
/// the title fills whose host copy no statement fed and no list wrote
/// ([`used`]).
#[cfg(feature = "diagnostics")]
static UNFED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Diagnostics: a use of title texture `resource`, one the title fills
/// ([`title_written`]): a table's read, a copy's source, the upscaler's
/// input (not the making of a slot). A host copy the title's events feed is
/// counted by them (`crate::texevents::serves`, with its check); one no
/// statement fed and no list wrote holds zeros, and is counted here and
/// named once per description (the first 64): what it is, how it came to
/// be and whether the title's events reach it
/// (`crate::resource::describe_at`). A kind named here in the world is a
/// kind of texture with no statement.
#[cfg(feature = "diagnostics")]
pub(crate) fn used(resource: This) {
    if crate::texevents::serves(resource) || crate::resource::host_wrote(resource) {
        return;
    }
    for n in &UNFED {
        n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let Some((memory, desc)) = crate::resource::texture_memory(resource) else { return };
    let (width, height, slices, levels, format) = desc.brief();
    let shape = format!("{width}x{height}x{slices}, {levels} levels, format {format}");
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= 64 || seen.contains(&shape) {
            return;
        }
        seen.push(shape.clone());
    }
    tracing::debug!(
        frame = crate::frame::current(),
        address = format_args!("{:#x}", memory as usize),
        texture = %crate::resource::describe_at(memory as u64, Some(resource)),
        "a texture used before any statement of the title's or copy on the card reached it, of a description not \
         named yet: {shape}"
    );
}

/// Diagnostics: the line of [`used`], per frame since the last.
#[cfg(feature = "diagnostics")]
pub(crate) fn unfed_line(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    tracing::debug!(
        "  textures used before any statement of the title's or copy on the card reached them (a table's read, a \
         copy's source, the upscaler's input; their host copies hold zeros) per frame: {:.2}, since the start {}",
        UNFED[0].swap(0, Relaxed) as f64 / frames,
        UNFED[1].load(Relaxed),
    );
}

/// Whether a host texture's contents are the title's to state (it fills
/// them itself): a texture the host GPU does not render to or write.
#[cfg(feature = "diagnostics")]
pub(crate) fn title_written(texture: &ID3D12Resource) -> bool {
    const TARGET_DEPTH_UNORDERED: i32 = 0x7;
    // SAFETY: a live resource.
    unsafe { texture.GetDesc() }.Flags.0 & TARGET_DEPTH_UNORDERED == 0
}

/// One subresource to detile into upload memory: the title's level and
/// array slice, and where its rows go (the footprint's offset is from
/// `data`) with their count.
pub(crate) struct Part {
    pub(crate) mip: u32,
    pub(crate) slice: u32,
    pub(crate) footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    pub(crate) rows: u32,
}

/// Detiles the subresources `parts` of a texture laid out as `layout` from
/// `tiled` (its memory from the start, at least as far as the levels named
/// reach) into upload memory at `data`. False if one could not be detiled
/// (said once).
pub(crate) fn detile_into(layout: &larp_formats::texture::Layout, tiled: &[u8], data: *mut u8, parts: &[Part]) -> bool {
    let _zone = larp_tracy::zone!("texture: detile");
    for p in parts {
        let f = p.footprint.Footprint;
        let pitch = f.RowPitch as usize;
        let len = pitch * p.rows as usize * f.Depth as usize;
        // SAFETY: the caller's upload memory holds every part's footprint.
        let linear = unsafe { std::slice::from_raw_parts_mut(data.add(p.footprint.Offset as usize), len) };
        if let Err(e) = layout.detile(tiled, p.mip, p.slice, linear, pitch, pitch * p.rows as usize) {
            once!(?e, mip = p.mip, slice = p.slice, desc = ?layout.desc, "texture of a title event not detiled");
            return false;
        }
    }
    true
}

/// Whether title memory `[at, at + len)` may be detiled straight into
/// upload memory without first being copied through a host staging buffer:
/// cached unified memory with no scattered lazy windows or holes, and every
/// byte currently committed and readable. This is the target's equivalent of
/// the xmem cached-UMA `tex_fresh`/`tex_direct`/`committed` freshness check,
/// used by `crate::texevents` when `LARP_TEXEVENTS_DIRECT` is enabled.
pub(crate) fn direct_detile_ready(at: *const u8, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let start = at as usize;
    let windowed = crate::um::lazy::linear(start, len).is_some();
    crate::um::tex_fresh()
        && crate::um::tex_direct(start, len, windowed)
        && committed(at, len)
}

/// Whether `[at, at + len)` is committed memory (streamed textures may be
/// unmapped until their pages arrive).
pub(crate) fn committed(at: *const u8, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    if let Some(there) = crate::um::lazy::there(at as usize, len) {
        return there;
    }
    // On cached APU memory a fully resident, directly readable lazy range
    // is there without asking the kernel page by page.
    if crate::um::tex_direct(
        at as usize,
        len,
        crate::um::lazy::linear(at as usize, len).is_some(),
    ) && crate::um::resident(at as usize, len)
    {
        return true;
    }
    let (there, of) = readable(at as usize, len, true);
    there == of
}

// The two questions above and below are not put to `VirtualQuery`, which
// answers with the length of the run of pages in the same state, found by
// walking the page tables to the run's end: 8.8 ms for one question in the
// title's 1.1 GB block (round 6). Asked three or more times for each of
// 3,000 textures a frame, the walks took 208-264 ms a frame, and
// the submitting thread's write-watch askings waited behind them (one run:
// 8-22 askings a frame of 6-21 ms each, 46-172 ms).

/// Of the kernel's pages that hold `[at, at + len)` (`len > 0`): how many
/// can be read, and how many there are; with `all`, it stops at the first
/// that cannot. One question to the kernel for up to 256 pages at once
/// (`QueryWorkingSetEx`: the state of each page asked about, no walk); a
/// page not in the working set may still be there (never touched, or
/// trimmed), and a one-byte read through the kernel says.
/// A page that is committed and may not be read counts as not there, which
/// is what the callers ask for: they read or write the memory next.
fn readable(at: usize, len: usize, all: bool) -> (usize, usize) {
    const KERNEL_PAGE: usize = 4096;
    if !crate::um::lazy::touches(at, len) {
        return readable_plain(at, len, all);
    }
    let of = at.saturating_add(len - 1) / KERNEL_PAGE - at / KERNEL_PAGE + 1;
    let (mut there, mut done) = (0, 0);
    while done < len {
        let (piece, n) = crate::um::lazy::run(at + done, len - done);
        let pages = (at + done + n - 1) / KERNEL_PAGE - (at + done) / KERNEL_PAGE + 1;
        match piece {
            crate::um::lazy::Piece::Through(_) => there += pages,
            crate::um::lazy::Piece::Hole => {
                if all {
                    return (there, of);
                }
            }
            crate::um::lazy::Piece::Plain => {
                let (found, asked) = readable_plain(at + done, n, all);
                there += found;
                if all && found != asked {
                    return (there, of);
                }
            }
        }
        done += n;
    }
    (there.min(of), of)
}

fn readable_plain(at: usize, len: usize, all: bool) -> (usize, usize) {
    use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    const KERNEL_PAGE: usize = 4096;
    let (first, last) = (at / KERNEL_PAGE, at.saturating_add(len - 1) / KERNEL_PAGE);
    let of = last - first + 1;
    let mut there = 0;
    // SAFETY: plain data.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    let mut page = first;
    while page <= last {
        let n = (last - page + 1).min(info.len());
        for (i, entry) in info[..n].iter_mut().enumerate() {
            entry.VirtualAddress = ((page + i) * KERNEL_PAGE) as *mut _;
        }
        // SAFETY: `n` entries of the size given; our own process.
        let asked = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                info.as_mut_ptr().cast(),
                (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        for (i, entry) in info[..n].iter().enumerate() {
            // Bit 0 of the answer: the page is in the working set.
            // SAFETY: plain data the query filled in.
            let valid = asked && unsafe { entry.VirtualAttributes.Flags } & 1 != 0;
            let mut byte = [0u8];
            if valid || crate::host::read_into(((page + i) * KERNEL_PAGE) as *const u8, &mut byte) {
                there += 1;
            } else if all {
                return (there, of);
            }
        }
        page += n;
    }
    (there, of)
}

/// How many bytes of `[at, at + len)` are committed memory: all of a
/// texture that is there, some of one streaming in (its smaller mips lie
/// at the start of its memory, and their pages are mapped first), none of
/// one not there. With neither the first nor the last page committed the
/// answer is none without a look at the pages between (two queries).
/// (Every build: `LARP_FILLED_LEVELS`, `crate::texevents`.)
pub(crate) fn mapped_bytes(at: *const u8, len: usize) -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32QueryWorkingSetEx, PSAPI_WORKING_SET_EX_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if len == 0 {
        return 0;
    }
    let start = at as usize;
    let end = start.saturating_add(len);
    if crate::um::resident(start, len) {
        return len as u64;
    }
    // Streamed textures lie in views of physical pages, of which the runtime
    // knows which are there: one look, before asking the host 64 KiB at a time.
    if let Some(there) = crate::inplace::shown_bytes(start, len) {
        return there;
    }
    if crate::um::lazy::touches(start, len) {
        const BLOCK: usize = 64 << 10;
        let mut there = 0u64;
        let mut block = start & !(BLOCK - 1);
        while block < end {
            let (lo, hi) = (block.max(start), block.saturating_add(BLOCK).min(end));
            if readable(lo, 1, true).0 == 1 {
                there += (hi - lo) as u64;
            }
            block = block.saturating_add(BLOCK);
        }
        return there;
    }
    if !committed(at, 1) && !committed((end - 1) as *const u8, 1) {
        return 0;
    }
    // By 64 KiB block, one page asked of each: the title's memory is
    // mapped in blocks of that size (the console's page), and the
    // answer is a measure of how much of a texture has arrived, not a
    // promise that every byte can be read. By page, a texture half there
    // cost a failed kernel read for each of its missing pages at each
    // asking: 1,663 textures "uploaded in part", asked every frame, took
    // 90-160 ms a frame.
    const BLOCK: usize = 64 << 10;
    const KERNEL_PAGE: usize = 4096;
    let last_byte = start.saturating_add(len - 1);
    let (first, last) = (start / BLOCK, last_byte / BLOCK);
    // SAFETY: plain data.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    let mut there = 0u64;
    let mut block = first;
    while block <= last {
        let n = (last - block + 1).min(info.len());
        for (i, entry) in info[..n].iter_mut().enumerate() {
            let lo = ((block + i) * BLOCK).max(start);
            entry.VirtualAddress = (lo & !(KERNEL_PAGE - 1)) as *mut _;
        }
        // SAFETY: `n` entries of the size given; our own process.
        let asked = unsafe {
            K32QueryWorkingSetEx(
                GetCurrentProcess(),
                info.as_mut_ptr().cast(),
                (n * size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32,
            )
        } != 0;
        for (i, entry) in info[..n].iter().enumerate() {
            let base = (block + i) * BLOCK;
            let lo = base.max(start);
            let hi = base.saturating_add(BLOCK).min(end);
            let probe = (lo & !(KERNEL_PAGE - 1)) as *const u8;
            // SAFETY: plain data the query filled in.
            let valid = asked && unsafe { entry.VirtualAttributes.Flags } & 1 != 0;
            let mut byte = [0u8];
            if valid || crate::host::read_into(probe, &mut byte) {
                there += (hi - lo) as u64;
            }
        }
        block += n;
    }
    there
}

#[cfg(test)]
mod gpu_written_tests {
    use super::{D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE,
        D3D12_TEXTURE_LAYOUT_UNKNOWN, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC, GpuWritten, low_bits};

    fn texture(levels: u16, layers: u16) -> GpuWritten {
        GpuWritten::of(&D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: 8,
            Height: 8,
            DepthOrArraySize: layers,
            MipLevels: levels,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        })
    }

    #[test]
    fn a_copy_marks_only_its_level_and_whole_from_tracks_the_lowest() {
        let w = texture(2, 1);
        assert_eq!(w.record(Some(1)), 0b10);
        assert_eq!(w.submitted_of(0, 2), 0);
        w.submit(0b10);
        assert_eq!(w.submitted_of(0, 2), 0b10);
        assert_eq!(w.submitted_of(1, 1), 0b1);
        assert!(!w.whole());
        assert_eq!(w.record(Some(0)), 0b01);
        assert!(w.whole());
        // A second level of a layer array does not mark the first whole.
        let a = texture(2, 2);
        assert_eq!(a.record(Some(3)), 1 << 3);
        assert!(!a.whole());
        assert_eq!(a.record(Some(2)) | a.record(Some(1)) | a.record(Some(0)), 0b1111);
        assert!(a.whole());
    }

    #[test]
    fn more_than_64_subresources_are_not_told_apart() {
        let many = texture(8, 16);
        assert_eq!(many.all(), 0);
        assert_eq!(many.record(None), 0);
        assert_eq!(many.record(Some(0)), 0);
        assert_eq!(low_bits(64), u64::MAX);
        assert_eq!(low_bits(3), 0b111);
    }

    #[test]
    fn submitted_bits_start_at_the_requested_subresource() {
        let w = texture(4, 1);
        w.submit(w.record(Some(2)));
        assert_eq!(w.submitted_of(0, 4), 0b100);
        assert_eq!(w.submitted_of(2, 2), 0b1);
        assert_eq!(w.submitted_of(2, 1), 0b1);
        assert_eq!(w.submitted_of(3, 1), 0);
    }
}
