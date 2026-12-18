//! `vodka warm`: host pipelines made ahead of a run from the title's
//! recorded creations (`created-pipelines.bin`), in processes of their own:
//! a driver compiler that crashes or hangs costs one pipeline.
//!
//! The work is done onto the existing pipeline blob cache and warm
//! manifest (`LARP_CACHE_DIR/pipelines`), by the same `HostPipeline::new`
//! path a run uses. `warm-done.txt`, `warm-bad.txt` and
//! `warm-refused.txt` beside them let a later invocation resume and leave
//! known-bad keys out.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use larp_gpu::pipeline::known;

/// A pipeline that takes longer is taken for one the compiler hangs on.
const LONGEST: Duration = Duration::from_secs(45);

/// As the runs count one that takes long.
const SLOW_MS: f64 = 1000.0;

const REFUSED_RUNS: usize = 2;

fn refusals<'a>(listed: &'a str, revision: &str) -> HashMap<&'a str, usize> {
    let mut runs = HashMap::new();
    for line in listed.lines() {
        if let Some((of, key)) = line.split_once(' ')
            && of == revision
        {
            *runs.entry(key).or_default() += 1;
        }
    }
    runs
}

/// Configures the shader cache, replacements and host device exactly as
/// `prepare-shaders` and a run do, and returns the pipelines folder beside
/// the shader cache.
fn setup() -> Result<PathBuf> {
    let cfg = larp_core::Config::load()?;
    let cache_dir = cfg.cache_subdir("shaders")?;
    let pipelines = cache_dir.with_file_name("pipelines");
    larp_hle::modules::d3d12x::use_shader_cache(cache_dir);
    larp_hle::modules::d3d12x::shader_replace::open().map_err(anyhow::Error::msg)?;
    larp_hle::modules::d3d12x::prepare_host_for_cache();
    Ok(pipelines)
}

pub fn run(
    jobs: Option<usize>,
    limit: Option<usize>,
    again: bool,
    used: bool,
    these: Option<String>,
) -> Result<()> {
    let dir = setup()?;
    if let Some(these) = these {
        return make(&dir, &these);
    }
    let began = Instant::now();
    let catalog = known::warm_catalog(&dir);
    let fingerprint = known::fingerprint();
    let revision = fingerprint.clone();
    let durable = known::on_disk_keys();
    let done_file = dir.join("warm-done.txt");
    let bad_file = dir.join("warm-bad.txt");
    let refused_file = dir.join("warm-refused.txt");
    let listed = std::fs::read_to_string(&done_file).unwrap_or_default();
    let mut done: HashSet<String> = HashSet::new();
    for line in listed.lines() {
        if let Some((of, key)) = line.split_once(' ')
            && of == fingerprint
        {
            done.insert(key.to_owned());
        }
    }
    let bad_text = std::fs::read_to_string(&bad_file).unwrap_or_default();
    let bad: HashSet<String> = bad_text
        .lines()
        .filter_map(known::bad_line_key)
        .map(str::to_owned)
        .collect();
    let refused_before = std::fs::read_to_string(&refused_file).unwrap_or_default();
    let given_up: HashSet<String> = refusals(&refused_before, &revision)
        .into_iter()
        .filter(|&(_, runs)| runs >= REFUSED_RUNS)
        .map(|(key, _)| key.to_owned())
        .collect();
    // Used/drawn and quad-variant bases come first; the catalogue is
    // already ordered that way (`known::warm_catalog`).
    let early: HashSet<String> = catalog.drawn.union(&catalog.quads).cloned().collect();
    let mut all: Vec<usize> = Vec::new();
    for entry in &catalog.entries {
        let key = entry.key.as_str();
        if bad.contains(key) || given_up.contains(key) {
            continue;
        }
        if used && !early.contains(key) {
            continue;
        }
        if !again {
            if done.contains(key) {
                continue;
            }
            if durable.as_ref().is_some_and(|d| d.contains(key)) {
                continue;
            }
        }
        all.push(entry.record);
    }
    all.truncate(limit.unwrap_or(usize::MAX));
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut jobs = jobs.unwrap_or(cores * 2 / 3).max(1);
    jobs = larp_gpu::pipeline::compile_slots(jobs).max(1);
    if larp_shader::emit::host_is_amd() {
        jobs = jobs.min(8);
    }
    let made_before = match &durable {
        Some(on_disk) => catalog
            .entries
            .iter()
            .filter(|e| on_disk.contains(&e.key))
            .count(),
        None => catalog
            .entries
            .iter()
            .filter(|e| done.contains(&e.key))
            .count(),
    };
    println!(
        "{} pipelines known, {} made before ({fingerprint}), {} bad, {} refused by the host; {} to make, {jobs} processes",
        catalog.entries.len(),
        made_before,
        bad.len(),
        given_up.len(),
        all.len()
    );
    let key_at: HashMap<usize, String> = catalog
        .entries
        .iter()
        .map(|e| (e.record, e.key.clone()))
        .collect();
    let total = all.len();
    let progress = AtomicUsize::new(0);
    let state = Mutex::new((Vec::<f64>::new(), 0usize, 0usize));
    let done_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&done_file)?,
    );
    let slow_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("slow-pipelines.txt"))?,
    );
    let bad_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&bad_file)?,
    );
    let refused_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&refused_file)?,
    );
    run_batches(
        &all,
        jobs,
        start_worker,
        |n, ms, there| {
            let key = key_at.get(&n).map(String::as_str).unwrap_or("?");
            if ms >= SLOW_MS {
                let _ = writeln!(lock(&slow_out), "{key} {ms:.0}");
            }
            let mut state = lock(&state);
            state.0.push(ms);
            state.1 += usize::from(!there);
            let count = state.0.len();
            let elapsed = began.elapsed();
            let timed = durable.is_some() && {
                let period = elapsed.as_secs() as usize / 3;
                period > progress.fetch_max(period, Ordering::Relaxed)
            };
            if count.is_multiple_of(1000) || timed || durable.is_some() && count == 1 {
                println!("{count} of {total}, {:.0} s", elapsed.as_secs_f64());
            }
            drop(state);
            if there {
                let _ = writeln!(lock(&done_out), "{fingerprint} {key}");
            } else {
                let _ = writeln!(lock(&refused_out), "{revision} {key}");
            }
        },
        |n, why| {
            let key = key_at.get(&n).map(String::as_str).unwrap_or("?");
            println!("pipeline {n} {key}: {why}");
            // The title leaves out what `warm-bad.txt` names for good, so only
            // a crash or a hang goes there. A worker that ended with an
            // ordinary exit code did not crash the compiler: the title makes
            // that pipeline itself, under its own crash guard.
            if known::ends_compiler(&why) {
                let _ = writeln!(lock(&bad_out), "{key} {why}");
            }
            lock(&state).2 += 1;
        },
    )?;
    let (mut times, refused, crashed) = state.into_inner().unwrap_or_else(|e| e.into_inner());
    times.sort_by(f64::total_cmp);
    let at = |q: f64| {
        times
            .get((times.len() as f64 * q) as usize)
            .copied()
            .unwrap_or(0.0)
    };
    println!(
        "{} made in {:.0} s ({refused} have no host pipeline, {crashed} ended their process); ms each: median {:.1}, p90 {:.1}, p99 {:.1}, most {:.0}, sum {:.0} s",
        times.len(),
        began.elapsed().as_secs_f64(),
        at(0.5),
        at(0.9),
        at(0.99),
        times.last().copied().unwrap_or(0.0),
        times.iter().sum::<f64>() / 1e3
    );
    Ok(())
}

fn run_batches(
    all: &[usize],
    jobs: usize,
    start: impl Fn(&[usize]) -> Result<Child> + Sync,
    each: impl Fn(usize, f64, bool) + Sync,
    bad: impl Fn(usize, String) + Sync,
) -> Result<()> {
    let chunks: Vec<&[usize]> = all.chunks(256).collect();
    let next = AtomicUsize::new(0);
    // Stop launching workers after a setup failure. In-flight workers can still report.
    let failure = OnceLock::new();
    std::thread::scope(|s| {
        for _ in 0..jobs.min(chunks.len()) {
            s.spawn(|| {
                while let Some(&chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let mut rest = chunk;
                    while !rest.is_empty() {
                        if failure.get().is_some() {
                            return;
                        }
                        let outcome = start(rest)
                            .context("could not start warm worker")
                            .and_then(|process| child(process, &each));
                        match outcome {
                            Ok(Some((made, why))) => {
                                let remaining = &rest[made.min(rest.len())..];
                                let Some((&n, after)) = remaining.split_first() else {
                                    break;
                                };
                                bad(n, why);
                                rest = after;
                            }
                            Ok(None) => break,
                            Err(error) => {
                                let _ = failure.set(error);
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    failure.into_inner().map_or(Ok(()), Err)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn start_worker(these: &[usize]) -> Result<Child> {
    let exe = std::env::current_exe().context("could not locate the warm worker executable")?;
    let list: Vec<String> = these.iter().map(usize::to_string).collect();
    let mut command = Command::new(&exe);
    command
        .args(["warm", "--these", &list.join(",")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const IDLE_PRIORITY_CLASS: u32 = 0x40;
        command.creation_flags(IDLE_PRIORITY_CLASS);
    }
    command
        .spawn()
        .with_context(|| format!("could not spawn {}", exe.display()))
}

/// Under Wine the postmortem debugger may inherit the worker's stdout. EOF
/// then says nothing about the worker being alive. Conversely, closing stdout
/// need not mean the process exited. Poll the pipe and the process separately;
/// the no-progress deadline covers *both* and does not wait for a debugger.
fn checkpoint_worker(
    mut worker: Child,
    mut each: impl FnMut(usize, f64, bool),
) -> Result<Option<(usize, String)>> {
    use std::ffi::c_void;
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(
            pipe: *mut c_void,
            data: *mut c_void,
            capacity: u32,
            read: *mut u32,
            available: *mut u32,
            left: *mut u32,
        ) -> i32;
    }
    let mut out = worker
        .stdout
        .take()
        .context("warm worker stdout unavailable")?;
    let mut bytes = [0; 8192];
    let mut line = Vec::new();
    let mut made = 0;
    let mut last = Instant::now();
    let mut status = None;
    loop {
        let mut available = 0u32;
        // SAFETY: stdout stays live, the only requested output is one DWORD.
        let open = unsafe {
            PeekNamedPipe(
                out.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        } != 0;
        if open && available > 0 {
            let len = bytes.len().min(available as usize);
            let n = out.read(&mut bytes[..len])?;
            for &c in &bytes[..n] {
                if c != b'\n' {
                    line.push(c);
                    continue;
                }
                if let Ok(record) = std::str::from_utf8(&line) {
                    let mut words = record.split_ascii_whitespace();
                    match words.next() {
                        Some("at") => {
                            last = Instant::now();
                        }
                        Some("made") => {
                            if let (Some(index), Some(ms), Some(valid)) = (
                                words.next().and_then(|v| v.parse().ok()),
                                words.next().and_then(|v| v.parse().ok()),
                                words.next(),
                            ) {
                                each(index, ms, valid == "1");
                                made += 1;
                                last = Instant::now();
                            }
                        }
                        _ => (),
                    }
                }
                line.clear();
            }
        } else if let Some(exit) = status {
            // Checked for buffered reports again *after* observing exit.
            let exit: std::process::ExitStatus = exit;
            return Ok((!exit.success()).then(|| (made, exit.to_string())));
        } else if let Some(exit) = worker.try_wait()? {
            status = Some(exit);
            continue;
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
        if last.elapsed() >= LONGEST {
            // No blocking wait after TerminateProcess: a debugger can hold a
            // faulting thread suspended even during its last instructions.
            if worker.try_wait()?.is_none() {
                worker.kill().context("stopping unresponsive warm worker")?;
            }
            return Ok(Some((
                made,
                format!("unresponsive for {} s", LONGEST.as_secs()),
            )));
        }
    }
}

/// On abnormal exit, return the number of reports before the failure and the exit reason.
fn child(process: Child, each: impl FnMut(usize, f64, bool)) -> Result<Option<(usize, String)>> {
    checkpoint_worker(process, each)
}

/// What such a process does.
fn make(dir: &Path, these: &str) -> Result<()> {
    let these: Vec<usize> = these
        .split(',')
        .map(|n| n.parse().context("--these"))
        .collect::<Result<_>>()?;
    let mut out = std::io::stdout();
    known::warm_make(dir, &these, |n, came| {
        let told = match came {
            None => writeln!(out, "at {n}"),
            Some((ms, there)) => writeln!(out, "made {n} {ms:.2} {}", u8::from(there)),
        };
        if told.and_then(|()| out.flush()).is_err() {
            // Whoever asked is gone.
            std::process::exit(1);
        }
    });
    let _ = out.flush();
    std::process::exit(0)
}
