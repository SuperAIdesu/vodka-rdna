//! The title's recorded pipeline creations as a catalogue for `vodka warm`,
//! the offline pre-warm of the pipeline blob cache in child processes: a
//! driver compiler that crashes or hangs costs one pipeline, not the run.
//!
//! The catalogue is the existing list of creations
//! (`created-pipelines.bin` / `created-shaders.bin`, with the drawn and quad
//! lists beside them), not a new format: every record's key is worked out as
//! the runtime does (`make::key_of`). Offline warm makes a host pipeline for
//! each record in a worker process, which writes its blob through the same
//! cache (`blobs`) and records its blob name in the warm manifest
//! (`manifest`) as a run does. A later run passes over a pipeline whose blob
//! the manifest names and the disk holds.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::created;
use super::{Shader, manifest, samplers};

/// One recorded title pipeline in warm order.
#[derive(Clone, Debug)]
pub struct WarmEntry {
    /// The title pipeline's key (`make::key_of`), 32 hex digits.
    pub key: String,
    /// Its record number in the creation list (what a warm worker is handed).
    pub record: usize,
    /// 0: drawn/used, 1: quad variant or compute (early), 2: other creations.
    pub priority: u8,
}

/// The recorded pipelines, ordered for warm, and the used/drawn sets beside
/// them.
#[derive(Clone, Debug, Default)]
pub struct WarmCatalog {
    pub entries: Vec<WarmEntry>,
    pub drawn: HashSet<String>,
    pub quads: HashSet<String>,
}

/// Reads the creation list in `dir` and orders its unique keys: drawn/used
/// pipelines first, then quad-variant bases and compute pipelines, then the
/// rest by key.
pub fn warm_catalog(dir: &Path) -> WarmCatalog {
    manifest::load();
    let drawn = created::drawn_in(dir);
    let quads = created::quads_in(dir);
    let list = created::list_in(dir);
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for (record, listed) in list.iter().enumerate() {
        let key = listed.key();
        if !seen.insert(key.clone()) {
            continue;
        }
        let compute = matches!(listed.shaders.as_slice(), [(stage, _)] if *stage == "compute");
        let priority = if drawn.contains(&key) {
            0
        } else if quads.contains(&key) || compute {
            1
        } else {
            2
        };
        entries.push(WarmEntry {
            key,
            record,
            priority,
        });
    }
    entries.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.key.cmp(&b.key)));
    WarmCatalog {
        entries,
        drawn,
        quads,
    }
}

/// This build's pipeline manifest identity as 32 hex digits, for the warm
/// done/refused lists; the same list is not reused across a change of the
/// executable, translations, replacements, runtime or switches.
pub fn fingerprint() -> String {
    manifest::load();
    manifest::identity_hex().unwrap_or_else(|| "no-manifest-identity".to_owned())
}

/// Keys in the warm manifest whose blob is on disk, or `None` when no
/// manifest of this build is loaded (`LARP_WARM_MANIFEST` off or no cache
/// folder): `warm` then falls back to its done list alone.
pub fn on_disk_keys() -> Option<HashSet<String>> {
    manifest::load();
    manifest::loaded().then(manifest::on_disk_keys)
}

/// Whether a warm worker's end, as `warm` words it, means the driver's
/// compiler crashed or hung on its pipeline: an exception code (`0xC...`,
/// what a worker ends with on a crash) or no answer in time. An ordinary exit
/// code is not: a worker that could not write its cache (a full disk exits
/// with 2) leaves a pipeline the compiler never failed on.
pub fn ends_compiler(why: &str) -> bool {
    let Some(code) = why.trim().strip_prefix("exit code: ") else {
        return true;
    };
    let code = code.trim();
    let code = match code.strip_prefix("0x").or_else(|| code.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => code.parse::<i64>().ok().map(|c| c as u32),
    };
    code.is_none_or(|c| c >= 0xC000_0000)
}

/// The pipeline a line of `warm-bad.txt` leaves out: its first word, unless
/// the line is a comment or the rest records an end that is not the
/// compiler's ([`ends_compiler`]); lists written before that check named
/// those too.
pub fn bad_line_key(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if line.starts_with('#') {
        return None;
    }
    let (key, why) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    if key.is_empty() || (!why.trim().is_empty() && !ends_compiler(why)) {
        return None;
    }
    Some(key)
}

/// Makes the host pipelines at the record numbers `which` in `dir`'s
/// creation list, one after another, and lets each go again: the pipeline
/// blob cache keeps their blobs. `each` is told the record number before,
/// and what came of it after: milliseconds and whether there is a host
/// pipeline (its blob on disk, made, loaded, or passed over for one already
/// there).
pub fn warm_make(dir: &Path, which: &[usize], mut each: impl FnMut(usize, Option<(f64, bool)>)) {
    let _ = crate::host::host();
    manifest::load();
    // The worker writes its batch's blobs; let its queue wait for room.
    super::blobs::waits_for_room();
    let wanted: HashSet<usize> = which.iter().copied().collect();
    let entries: HashMap<usize, created::Listed> =
        created::list_at(dir, &wanted).into_iter().collect();
    let hashes: HashSet<String> = entries
        .values()
        .flat_map(|listed| listed.shaders.iter().map(|(_, hash)| hash.clone()))
        .collect();
    let containers = created::containers_for_in(dir, &hashes);
    for &n in which {
        let Some(listed) = entries.get(&n) else {
            each(n, None);
            each(n, Some((0.0, false)));
            continue;
        };
        each(n, None);
        let began = Instant::now();
        let key = listed.key();
        let mut there = false;
        if let Some(expected) = manifest::expected(&key)
            && super::blobs::on_disk(&expected)
        {
            there = true;
        } else {
            let shaders: Option<Vec<Arc<Shader>>> = listed
                .shaders
                .iter()
                .map(|(stage, hash)| {
                    containers
                        .get(hash)
                        .map(|container| super::shader(stage, container))
                })
                .collect();
            if let Some(shaders) = shaders {
                let graphics = listed.graphics();
                super::blobs::label(format!("warm {key} {shaders:?}"));
                let _ = super::blobs::take_last_name();
                let (made, passed) = super::blobs::unless_on_disk(true, || {
                    super::host::HostPipeline::new(&shaders, graphics.as_deref(), false)
                });
                let name = super::blobs::take_last_name();
                let run_own = samplers::take_run_own();
                if made.is_some() || passed {
                    manifest::note(&key, name, run_own);
                    there = true;
                }
            }
        }
        each(n, Some((began.elapsed().as_secs_f64() * 1e3, there)));
    }
    super::blobs::end_warm();
    if let Some(Err(error)) = manifest::flush() {
        tracing::warn!(error = %error, "pipeline warm manifest: not saved by warm worker");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_crashes_and_hangs_end_the_compiler() {
        assert!(super::ends_compiler("exit code: 0xc0000005"));
        assert!(super::ends_compiler("exit code: -1073741819"));
        assert!(super::ends_compiler("unresponsive for 45 s"));
        assert!(super::ends_compiler("ended the compiler in a run: []"));
        assert!(!super::ends_compiler("exit code: 2"));
        assert!(!super::ends_compiler("exit code: 1"));
    }

    #[test]
    fn bad_lines_without_a_compiler_failure_name_nothing() {
        assert_eq!(super::bad_line_key("k1 exit code: 0xc0000005"), Some("k1"));
        assert_eq!(
            super::bad_line_key("k2 ended the compiler in a run: []"),
            Some("k2")
        );
        assert_eq!(super::bad_line_key("k3"), Some("k3"));
        assert_eq!(super::bad_line_key("k4 exit code: 2"), None);
        assert_eq!(super::bad_line_key("# k5 exit code: 0xc0000005"), None);
        assert_eq!(super::bad_line_key(""), None);
    }
}
