use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::{
    config::{self, Config},
    settings::{self, DEFAULT, SETTINGS, Values},
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Play,
    Shaders,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Play => "Play",
            Self::Shaders => "Prepare Shaders",
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    kind: Kind,
    active: bool,
    message: String,
    done: Option<u64>,
    total: Option<u64>,
    failed: bool,
}

#[derive(Serialize, Clone)]
pub struct Line {
    pub source: &'static str,
    pub text: String,
}

#[derive(Default)]
struct Active {
    kind: Option<Kind>,
    child: Option<Child>,
    cancelled: bool,
}

#[derive(Clone, Default)]
pub struct Runner {
    active: Arc<Mutex<Active>>,
}

pub fn command(path: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

pub fn runtime_dir(exe: &Path) -> Result<PathBuf> {
    config::validate_path("larpExe", exe)?;
    Ok(exe
        .parent()
        .context("The LARP executable needs a parent directory")?
        .to_owned())
}

fn resolve_runtime_dir(
    root: &Path,
    game_dir: &Path,
    subdir: &str,
    marker: &str,
) -> Option<PathBuf> {
    [root.join(subdir), game_dir.join("bin").join(subdir)]
        .into_iter()
        .find(|dir| dir.join(marker).is_file())
}

/// Pulls the latest replacement shaders from OG VODKA (`skuza-oss/vodka`) into
/// `root/shader-replace/` before Play or Prepare Shaders (unless the user configured
/// a custom `shader_replace` path). Falls back to existing local shaders if offline.
fn sync_latest_og_shaders(config: &Config, root: &Path, output: &mut Output) -> Result<()> {
    if !config.paths.shader_replace.as_os_str().is_empty() {
        return Ok(());
    }
    output.message("Checking latest OG VODKA shaders…");
    match crate::runtimes::sync_latest_shaders(root, |message, bytes, total| {
        if let Some(total) = total.filter(|&t| t > 0) {
            let pct = (bytes.saturating_mul(100) / total).min(100);
            output.message(format!("{message} ({pct}%)"));
        } else {
            output.message(message);
        }
    }) {
        Ok(crate::runtimes::ShaderSyncOutcome::UpToDate { tag, count }) => {
            output.note(format!(
                "OG VODKA replacement shaders are up to date ({tag}, {count} files)."
            ));
            Ok(())
        }
        Ok(crate::runtimes::ShaderSyncOutcome::Updated {
            previous_tag,
            tag,
            count,
            removed,
        }) => {
            let detail = match previous_tag {
                Some(prev) if prev != tag => format!("{prev} -> {tag}"),
                _ => tag,
            };
            let pruned = if removed > 0 {
                format!(", {removed} retired removed")
            } else {
                String::new()
            };
            output.note(format!(
                "Updated OG VODKA replacement shaders ({detail}, {count} files{pruned})."
            ));
            Ok(())
        }
        Err(error) => {
            let dir = root.join("shader-replace");
            if crate::runtimes::has_local_shaders(&dir) {
                output.note(format!(
                    "Warning: could not check latest OG VODKA shaders ({error:#}); continuing with existing local shader-replace/."
                ));
                Ok(())
            } else {
                anyhow::bail!(
                    "Missing 'shader-replace' folder next to vodka.exe ({}) and could not download latest OG VODKA shaders: {error:#}",
                    dir.display()
                );
            }
        }
    }
}

/// Warns in the launcher console before Play / Prepare Shaders when foreign
/// files (such as Victory/ReVictory or LarpCity shader packs) are mixed into
/// VODKA's `shader-replace/` folder.
fn warn_foreign_shaders(config: &Config, root: &Path, output: &mut Output) {
    let Some(dir) = crate::pcsetup::resolve_shader_replace_dir(config, root) else {
        return;
    };
    let audit = crate::pcsetup::audit_shader_replace(&dir);
    if audit.foreign_files.is_empty() {
        return;
    }
    let marker = if audit.has_victory_marker {
        " (Victory / ReVictory shader pack detected)"
    } else {
        ""
    };
    output.note(&format!(
        "Warning: found {} foreign file(s) in shader-replace{marker} — foreign shader packs can cause missing pipelines or a black 3D world. Remove foreign files from shader-replace to clean it.",
        audit.foreign_files.len(),
    ));
}

fn overlay_theme_env(theme: &config::Theme) -> String {
    let mut parts = Vec::with_capacity(1 + theme.colors.len());
    parts.push(theme.preset.clone());
    for (key, value) in &theme.colors {
        parts.push(format!("{key}={value}"));
    }
    parts.join(";")
}

/// The `LARP_*` variables `prepare_command` sets (or leaves unset on purpose) from the
/// launcher's settings. The settings page's own launch keys (`SETTINGS` entries with an `env`,
/// such as `LARP_RESOLUTION`) are managed too, through [`is_managed_larp_env`].
const MANAGED_LARP_ENV_KEYS: &[&str] = &[
    "LARP_LOG",
    "LARP_DIAGNOSTIC",
    "LARP_CRASH_LOG",
    "LARP_CRASH_DUMP_DIR",
    "LARP_D3D12_DRED",
    "LARP_D3D12_DEBUG",
    "LARP_STALL_S",
    "LARP_GAME_DIR",
    "LARP_CACHE_DIR",
    "LARP_SHADER_REPLACE",
    "LARP_DATA_DIR",
    "LARP_FSR_PATH",
    "LARP_MNK_BINDINGS",
    "LARP_OVERLAY_THEME",
    "LARP_OVERLAY_LANG",
    "LARP_OWNED",
    "LARP_RT",
    "LARP_SUBRENDER_WORKERS",
    "LARP_PIPELINE_WORKERS",
    "LARP_LAZY_PIPELINES",
    "LARP_PERF_OVERLAY",
    "LARP_HIDE_PIPELINE_BANNER",
    "LARP_GAME_LANGUAGE",
    "LARP_ULTRAWIDE",
    "LARP_NO_TEARING",
    "LARP_VSYNC",
    "LARP_ASYNC_COMPUTE",
    "LARP_WEATHER_FIX",
    "LARP_DS_TRIGGERS",
    "LARP_DS_HAPTICS",
    "LARP_DS_TRIGGER_STRENGTH",
    "LARP_DS_LIGHTBAR",
    "LARP_MIP_BIAS",
    "LARP_KEPT_MIPS_MB",
    "LARP_DSTORAGE_CACHE_GB",
    "LARP_SKIP_INTRO",
    "LARP_NO_MODS",
    "LARP_SCRIPT_HOOKS",
];

/// A `LARP_*` variable (its name in upper case) the launcher owns: cleared before each launch
/// so a value from an earlier run or the launcher's own environment cannot leak into this one.
/// Any other `LARP_*` variable is a user's diagnostic or tuning override and passes through.
fn is_managed_larp_env(upper_name: &str) -> bool {
    MANAGED_LARP_ENV_KEYS.contains(&upper_name)
        || SETTINGS
            .iter()
            .filter_map(|def| def.env)
            .any(|key| key.eq_ignore_ascii_case(upper_name))
}

fn prepare_command(config: &Config, root: &Path, kind: Kind) -> Result<Command> {
    let paths = &config.paths;
    ensure!(
        !config::is_launcher_exe(&paths.larp_exe),
        "VODKA Executable is set to vodka-launcher.exe (the launcher itself). Select vodka.exe in Settings -> Game & Paths."
    );
    let mut child = command(&paths.larp_exe);
    child.current_dir(root);
    child
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Clear only the launcher's own `LARP_*` keys: user overrides such as
    // `LARP_PIPELINE_WORKERS` or `LARP_RT_FAST_TRACE` reach the game (#57, #66).
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if is_managed_larp_env(&name) {
            child.env_remove(key);
        }
    }
    let diag = config.launch.diagnostic_mode;
    child
        .env("LARP_LOG", if diag { "info,larp=debug" } else { "info" })
        .env("NO_COLOR", "1")
        .env("RUST_BACKTRACE", if diag { "full" } else { "1" });
    if diag {
        child
            .env("LARP_DIAGNOSTIC", "1")
            .env("LARP_D3D12_DRED", "1")
            .env("LARP_D3D12_DEBUG", "1")
            .env("LARP_STALL_S", "10");
    }
    if let Ok(data) = config::data_dir(&paths.data_dir) {
        child.env("LARP_CRASH_LOG", data.join("7952987A").join("crashes.log"));
    }
    config::validate_path("gameDir", &paths.game_dir)?;
    config::validate_path("cacheDir", &paths.cache_dir)?;
    config::validate_path("shaderReplace", &paths.shader_replace)?;

    fs::create_dir_all(&paths.cache_dir).context("Creating the shader cache directory")?;
    child
        .env("LARP_GAME_DIR", &paths.game_dir)
        .env("LARP_CACHE_DIR", &paths.cache_dir);
    let shader_replace = if !paths.shader_replace.as_os_str().is_empty() {
        if !paths.shader_replace.is_dir() {
            anyhow::bail!(
                "The configured shader-replace folder does not exist: {}. Install the replacement shaders on the Runtimes page or fix Shader Replacements in Settings -> Advanced.",
                paths.shader_replace.display()
            );
        }
        paths.shader_replace.clone()
    } else {
        // Automatic bundled `shader-replace/` is synced from OG VODKA on launch.
        root.join("shader-replace")
    };
    child.env("LARP_SHADER_REPLACE", shader_replace);
    if let Some(workers) = config.launch.pipeline_workers {
        child.env("LARP_PIPELINE_WORKERS", workers.to_string());
    }
    if kind == Kind::Shaders {
        return Ok(child);
    }

    // A bindings.ini path kept in the config whose file is gone (a fresh install over the same
    // folder, or the file deleted) gets the default bindings written back, or else the
    // automatic location below, rather than refusing to start (#66). A path that names an
    // existing file of another kind is still refused.
    let configured_bindings = if paths.bindings.as_os_str().is_empty() {
        None
    } else {
        let is_ini = paths
            .bindings
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ini"));
        if is_ini && !paths.bindings.exists() {
            match crate::bindings::save(&paths.bindings, crate::bindings::Bindings::default()) {
                Ok(_) => eprintln!(
                    "bindings.ini was missing at {}: wrote the default bindings there",
                    paths.bindings.display()
                ),
                Err(error) => eprintln!(
                    "bindings.ini was missing at {} and could not be written ({error:#}): using the automatic location",
                    paths.bindings.display()
                ),
            }
        }
        if paths.bindings.exists() {
            config::validate_path("bindings", &paths.bindings)?;
            Some(paths.bindings.clone())
        } else {
            None
        }
    };
    let data = config::data_dir(&paths.data_dir)?;
    child.env("LARP_DATA_DIR", data);
    let fsr_dir = resolve_runtime_dir(
        root,
        &paths.game_dir,
        "fsr",
        "amd_fidelityfx_loader_dx12.dll",
    )
    .unwrap_or_else(|| root.join("fsr"));
    child.env("LARP_FSR_PATH", fsr_dir);
    let bindings_file = if let Some(configured) = configured_bindings {
        Some(configured)
    } else {
        let candidate = paths.game_dir.join("bindings.ini");
        if candidate.is_file() {
            Some(candidate)
        } else if crate::bindings::save(&candidate, crate::bindings::Bindings::default()).is_ok() {
            Some(candidate)
        } else {
            let fallback = paths.data_dir.join("bindings.ini");
            if fallback.is_file()
                || crate::bindings::save(&fallback, crate::bindings::Bindings::default()).is_ok()
            {
                Some(fallback)
            } else {
                None
            }
        }
    };
    if let Some(bindings) = bindings_file {
        child.env("LARP_MNK_BINDINGS", bindings);
    }
    child.env("LARP_OVERLAY_THEME", overlay_theme_env(&config.theme));
    if !config.launch.overlay_language.is_empty() && config.launch.overlay_language != "auto" {
        child.env("LARP_OVERLAY_LANG", &config.launch.overlay_language);
    } else if config.language.len() >= 2 && config.language[..2].eq_ignore_ascii_case("zh") {
        child.env("LARP_OVERLAY_LANG", &config.language);
    }

    let launch = &config.launch;
    if launch.resolution != DEFAULT {
        let resolution = SETTINGS.iter().find(|def| def.key == "resolution").unwrap();
        child.env(resolution.env.unwrap(), &launch.resolution);
    }
    let owned = [
        (launch.ultimate_edition, "9PN4LLBR8RCH"),
        (launch.vice_city_pack, "9PLVSSH8849X"),
    ]
    .into_iter()
    .filter_map(|(owned, id)| owned.then_some(id))
    .collect::<Vec<_>>();
    if !owned.is_empty() {
        child.env("LARP_OWNED", owned.join(","));
    }

    child
        .env("LARP_RT", "hardware")
        .env(
            "LARP_SUBRENDER_WORKERS",
            launch.subrender_workers.to_string(),
        )
        .env(
            "LARP_LAZY_PIPELINES",
            if launch.lazy_pipelines { "1" } else { "0" },
        )
        .env(
            "LARP_PERF_OVERLAY",
            if launch.perf_overlay { "1" } else { "0" },
        )
        .env("LARP_ULTRAWIDE", if launch.ultrawide { "1" } else { "0" });
    if launch.hide_pipeline_banner {
        child.env("LARP_HIDE_PIPELINE_BANNER", "1");
    }
    if !launch.game_language.is_empty() && launch.game_language != "auto" {
        child.env("LARP_GAME_LANGUAGE", &launch.game_language);
    }
    if !launch.allow_tearing {
        child.env("LARP_NO_TEARING", "1");
    }
    if launch.vsync {
        child.env("LARP_VSYNC", "1");
    }
    if !launch.async_compute {
        child.env("LARP_ASYNC_COMPUTE", "0");
    }
    if launch.weather_fix {
        child.env("LARP_WEATHER_FIX", "1");
    }
    // DualSense: left unset when on, so they turn on only while a PlayStation
    // pad is connected (`1` would force the PS5 rumble curve on Xbox pads too).
    if !launch.ds_triggers {
        child.env("LARP_DS_TRIGGERS", "0");
    }
    if !launch.ds_haptics {
        child.env("LARP_DS_HAPTICS", "0");
    }
    if matches!(launch.ds_trigger_strength.as_str(), "strong" | "medium" | "weak" | "off") {
        child.env("LARP_DS_TRIGGER_STRENGTH", &launch.ds_trigger_strength);
    }
    if launch.ds_lightbar != "dynamic" && !launch.ds_lightbar.is_empty() {
        child.env("LARP_DS_LIGHTBAR", &launch.ds_lightbar);
    }
    if let Some(bias) = launch.mip_bias {
        child.env("LARP_MIP_BIAS", bias.to_string());
    }
    if let Some(mb) = launch.kept_mips_mb {
        child.env("LARP_KEPT_MIPS_MB", mb.to_string());
    }
    if let Some(cap) = launch.dstorage_cache_gb {
        child.env("LARP_DSTORAGE_CACHE_GB", cap.to_string());
    }
    if !config.mods.enabled {
        child.env("LARP_NO_MODS", "1");
    } else {
        let active_hooks: Vec<&Path> = config
            .mods
            .script_hooks
            .iter()
            .filter(|h| h.enabled && h.path.is_file())
            .map(|h| h.path.as_path())
            .collect();
        if !active_hooks.is_empty()
            && let Ok(joined) = std::env::join_paths(&active_hooks)
        {
            child.env("LARP_SCRIPT_HOOKS", joined);
        }
    }

    child
        .arg("run")
        .arg(config::title_exe(&paths.game_dir).with_context(|| {
            format!("No executable named by {} in the game folder", config::MANIFEST)
        })?)
        .arg("--execute")
        .args(["--console", &launch.console]);
    for (flag, value) in [
        ("--stream-budget", launch.stream_budget),
        ("--card-budget", launch.card_budget),
    ] {
        if let Some(value) = value {
            child.arg(flag).arg(value.to_string());
        }
    }
    child.arg("--");
    if launch.skip_intro {
        // -skipToIIS passes the startup logos; LARP_SKIP_INTRO also skips the
        // intro movie (MiniXS's Bink skipper, GPL-3.0).
        child.env("LARP_SKIP_INTRO", "1");
        child.arg("-skipToIIS");
    }
    for (key, value) in &launch.custom_env {
        child.env(key, value);
    }
    Ok(child)
}

fn progress(text: &str) -> Option<(u64, u64)> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("PROGRESS ") {
        let (done, total) = rest.split_whitespace().next()?.split_once('/')?;
        let (done, total): (u64, u64) = (done.parse().ok()?, total.parse().ok()?);
        return (total > 0).then_some((done.min(total), total));
    }
    if let Some(rest) = text.strip_prefix("programs ") {
        let (done, total) = rest.trim().split_once(" translated of ")?;
        let (done, total): (u64, u64) = (
            done.parse().ok()?,
            total.split_whitespace().next()?.parse().ok()?,
        );
        return (total > 0).then_some((done.min(total), total));
    }
    None
}

fn read_lines(stream: impl Read, source: &'static str, output: mpsc::Sender<Line>) {
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&bytes)
                    .trim_end_matches(['\n', '\r'])
                    .to_owned();
                if output.send(Line { source, text }).is_err() {
                    break;
                }
            }
            Err(error) => {
                let _ = output.send(Line {
                    source,
                    text: format!("Reading process output: {error}"),
                });
                break;
            }
        }
    }
}

struct RunReport {
    exit: ExitStatus,
    unknown_prepare: bool,
    compatibility_mode: bool,
    /// The first Rust panic VODKA printed (`panicked at <file>:<line>`), if any.
    panic: Option<String>,
    /// VODKA's own crash report lines (`larp: unhandled exception …` and the
    /// `title said:` lines after it), when the run ended on a fault.
    fault: Vec<String>,
}

struct Output {
    app: AppHandle,
    log: File,
    started_at: Instant,
    status: Status,
}

impl Output {
    fn message(&mut self, message: impl Into<String>) {
        self.status.message = message.into();
        let _ = self.app.emit("process-status", &self.status);
    }

    fn lines(&mut self, lines: &[Line]) {
        let elapsed = self.started_at.elapsed().as_secs_f64();
        for line in lines {
            let _ = writeln!(self.log, "[+{elapsed:08.3}s] [{}] {}", line.source, line.text);
        }
        let _ = self.log.flush();
        let _ = self.app.emit("process-log", lines);
    }

    fn log_only(&mut self, text: &str) {
        let elapsed = self.started_at.elapsed().as_secs_f64();
        for line in text.lines() {
            let _ = writeln!(self.log, "[+{elapsed:08.3}s] [launcher] {line}");
        }
        let _ = self.log.flush();
    }

    fn note(&mut self, text: impl Into<String>) {
        self.lines(&[Line {
            source: "launcher",
            text: text.into(),
        }]);
    }
}

impl Runner {
    pub fn busy(&self) -> bool {
        self.active.lock().unwrap().kind.is_some()
    }

    pub fn stop(&self) -> Result<()> {
        let mut active = self.active.lock().unwrap();
        if active.kind.is_some() {
            active.cancelled = true;
            if let Some(child) = active.child.as_mut()
                && child.try_wait()?.is_none()
            {
                child.kill().context("Stopping vodka.exe")?;
            }
        }
        Ok(())
    }

    pub fn start(
        &self,
        app: AppHandle,
        base: &Path,
        mut config: Config,
        kind: Kind,
        changes: Values,
    ) -> Result<()> {
        let mut active = self.active.lock().unwrap();
        ensure!(active.kind.is_none(), "An operation is already running");
        config.validate()?;
        if matches!(kind, Kind::Play | Kind::Shaders) && kind == Kind::Play {
            if !config.launch.graphics_override {
                let tier = crate::presets::resolve_tier(&config.launch.graphics_preset, false);
                crate::presets::apply_to_launch(tier, &mut config.launch);
                let enforced = crate::presets::enforced_settings(tier);
                settings::save(&config.paths.data_dir, &enforced)?;
            } else {
                settings::save(&config.paths.data_dir, &changes)?;
            }
        }
        let root = runtime_dir(&config.paths.larp_exe)?;
        let mut first = prepare_command(&config, &root, kind)?;
        let safe_marker = base.join(SAFE_START_MARKER);
        let recompile_marker = base.join(UPDATE_RECOMPILE_MARKER);
        let safe_start = kind == Kind::Play && take_safe_start(&safe_marker);
        if safe_start {
            apply_safe_start(&mut first);
        }
        let logs = base.join("logs");
        fs::create_dir_all(&logs)?;
        first.env("LARP_CRASH_DUMP_DIR", &logs);
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join("launcher.log"))?;
        let mut output = Output {
            app,
            log,
            started_at: Instant::now(),
            status: Status {
                kind,
                active: true,
                message: String::new(),
                done: None,
                total: None,
                failed: false,
            },
        };
        *active = Active {
            kind: Some(kind),
            child: None,
            cancelled: false,
        };
        drop(active);
        let runner = self.clone();
        output.message(format!("Starting {}", kind.label()));
        thread::spawn(move || {
            let unix_now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let hw = crate::hardware::detect();
            output.log_only(&format!(
                "==================== SESSION START (unix={unix_now}) ====================\n\
                 launcher: {} (build {})\n\
                 hardware: gpu={} | cores={} | os={}\n\
                 options: console={} res={} diag={} async_compute={} lazy_pipelines={} workers={} weather_fix={}",
                env!("CARGO_PKG_VERSION"),
                env!("VODKA_BUILD_ID"),
                hw.gpu.as_deref().unwrap_or("unknown"),
                hw.logical_cores,
                hw.os,
                config.launch.console,
                config.launch.resolution,
                config.launch.diagnostic_mode,
                config.launch.async_compute,
                config.launch.lazy_pipelines,
                config.launch.subrender_workers,
                config.launch.weather_fix,
            ));
            output.note(format!(
                "{} • {}",
                kind.label(),
                config.paths.larp_exe.display()
            ));
            if config.launch.diagnostic_mode {
                output.note("Diagnostic Mode ON: LARP_LOG=info,larp=debug, LARP_D3D12_DRED=1, LARP_D3D12_DEBUG=1, LARP_STALL_S=10, RUST_BACKTRACE=full, minidumps enabled (expect lower FPS).");
            }
            if !config.launch.custom_env.is_empty() {
                let pairs = config
                    .launch
                    .custom_env
                    .iter()
                    .map(|(k, v)| {
                        let upper = k.to_ascii_uppercase();
                        if upper.starts_with("LARP_") {
                            if MANAGED_LARP_ENV_KEYS.contains(&upper.as_str()) {
                                format!("{k}={v} (overrides launcher setting)")
                            } else {
                                format!("{k}={v}")
                            }
                        } else {
                            format!("{k}=<redacted>")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                output.note(format!("Custom env: {pairs}"));
            }
            if safe_start {
                output.note("Safe start: the last Play ended with a GPU device reset, so this start runs with frame generation and Anti-Lag off. Your settings are unchanged: the next start uses them again.");
            }
            let result = runner.run(first, &config, &root, &recompile_marker, &mut output);
            let mut safe_next = false;
            if !runner.active.lock().unwrap().cancelled {
                if let Ok(report) = &result {
                    if kind == Kind::Shaders && report.exit.success() && recompile_marker.is_file() {
                        let _ = fs::remove_file(&recompile_marker);
                    }
                    if kind == Kind::Play
                        && !report.exit.success()
                        && report.panic.is_none()
                        && device_lost(report.exit.code())
                    {
                        safe_next = fs::write(&safe_marker, b"gpu device reset\n").is_ok();
                    }
                }
            }
            if kind == Kind::Play && config.launch.auto_minimize {
                if let Some(window) = output.app.get_webview_window("main") {
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
            }
            let mut active = runner.active.lock().unwrap();
            output.status.active = false;
            let message = if active.cancelled {
                if kind == Kind::Play {
                    "Game stopped".into()
                } else {
                    "Operation canceled".into()
                }
            } else {
                match result {
                    Ok(report) if report.exit.success() && report.compatibility_mode => {
                        "Shader translation finished in compatibility mode".into()
                    }
                    Ok(report) if report.exit.success() => format!("{} finished", kind.label()),
                    Ok(report) => {
                        output.status.failed = true;
                        let exit_summary = match report.exit.code() {
                            Some(raw) => format!("exit code {raw} ({:#010x})", raw as u32),
                            None => "terminated without exit code".into(),
                        };
                        output.log_only(&format!(
                            "process failed: {exit_summary}, elapsed={:.1}s, panic={:?}, fault_lines={}",
                            output.started_at.elapsed().as_secs_f64(),
                            report.panic,
                            report.fault.len(),
                        ));
                        let crash_tail = read_recent_crash_tail(&root, &config.paths.data_dir);
                        if !crash_tail.is_empty() {
                            output.log_only("--- recent crashes.log tail ---");
                            output.log_only(&crash_tail);
                            output.log_only("--- end crashes.log tail ---");
                        }
                        diagnose_exit(kind, &report, &root, &config.paths.data_dir)
                    }
                    Err(error) => {
                        output.status.failed = true;
                        format!("{error:#}")
                    }
                }
            };
            let message = if safe_next {
                format!("{message} The next Play starts once with frame generation and Anti-Lag off (safe start).")
            } else {
                message
            };
            output.note(&message);
            output.message(message);
            *active = Active::default();
        });
        Ok(())
    }

    fn run(
        &self,
        mut first: Command,
        config: &Config,
        root: &Path,
        recompile_marker: &Path,
        output: &mut Output,
    ) -> Result<RunReport> {
        let kind = output.status.kind;
        match kind {
            Kind::Play => {
                sync_latest_og_shaders(config, root, output)?;
                ensure!(!self.active.lock().unwrap().cancelled, "Operation canceled");
                warn_foreign_shaders(config, root, output);
                let update_recompile = recompile_marker.is_file();
                if update_recompile || first_start_prepare(root, &config.paths.cache_dir) {
                    self.prepare_before_play(
                        config,
                        root,
                        recompile_marker,
                        update_recompile,
                        output,
                    )?;
                }
            }
            Kind::Shaders => {
                sync_latest_og_shaders(config, root, output)?;
                ensure!(!self.active.lock().unwrap().cancelled, "Operation canceled");
                warn_foreign_shaders(config, root, output);
                first
                    .arg("prepare-shaders")
                    .arg(&config.paths.game_dir)
                    .arg("--pipelines");
                if let Some(workers) = config.launch.pipeline_workers {
                    first.arg("--jobs").arg(workers.to_string());
                }
            }
        };
        let report = self.execute(first, output, kind == Kind::Play && config.launch.auto_minimize)?;
        if kind == Kind::Shaders
            && !report.exit.success()
            && report.unknown_prepare
            && !self.active.lock().unwrap().cancelled
        {
            output.status.done = None;
            output.status.total = None;
            output.message("Translating shaders in compatibility mode");
            output.note("This LARP build uses translate --pipelines. Compatibility mode reports shader and pipeline results, and may leave the gameplay cache unchanged.");
            let mut fallback = prepare_command(config, root, kind)?;
            fallback
                .arg("translate")
                .arg(&config.paths.game_dir)
                .arg("--pipelines");
            if let Some(workers) = config.launch.pipeline_workers {
                fallback.arg("--jobs").arg(workers.to_string());
            }
            let mut report = self.execute(fallback, output, false)?;
            report.compatibility_mode = true;
            return Ok(report);
        }
        Ok(report)
    }

    /// Prepares shaders and pipelines before Play: either on a fresh install /
    /// newly shipped pipeline list, or when forced after a launcher update
    /// (`update_recompile`). After an update, preparation must succeed before
    /// launching the game so stale shaders/pipelines are never used; on a normal
    /// first start, a failed preparation only leaves the start slower. A cancel
    /// always stops Play.
    fn prepare_before_play(
        &self,
        config: &Config,
        root: &Path,
        recompile_marker: &Path,
        update_recompile: bool,
        output: &mut Output,
    ) -> Result<()> {
        if update_recompile {
            output.note("Update installed: recompiling shaders and pipelines before play");
            output.status.kind = Kind::Shaders;
            output.message("Update installed: recompiling shaders and pipelines");
        } else {
            output.note("First start: preparing shaders from your game files (once; later starts skip this)");
            output.status.kind = Kind::Shaders;
            output.message("First start: preparing shaders");
        }
        let mut prepare = prepare_command(config, root, Kind::Shaders)?;
        prepare
            .arg("prepare-shaders")
            .arg(&config.paths.game_dir)
            .arg("--pipelines");
        if let Some(workers) = config.launch.pipeline_workers {
            prepare.arg("--jobs").arg(workers.to_string());
        }
        let report = self.execute(prepare, output, false);
        output.status.kind = Kind::Play;
        output.status.done = None;
        output.status.total = None;
        ensure!(!self.active.lock().unwrap().cancelled, "Operation canceled");
        match report {
            Ok(report) if report.exit.success() => {
                if update_recompile {
                    let _ = fs::remove_file(recompile_marker);
                    output.note("Update installed: shaders and pipelines recompiled");
                } else {
                    output.note("First start: shaders prepared");
                }
            }
            Ok(report) if update_recompile => {
                let reason = diagnose_exit(Kind::Shaders, &report, root, &config.paths.data_dir);
                anyhow::bail!(
                    "Shader and pipeline recompilation after update failed: {reason}"
                );
            }
            Err(error) if update_recompile => {
                anyhow::bail!(
                    "Shader and pipeline recompilation after update failed ({error:#}). Click Play or Prepare Shaders again to retry."
                );
            }
            Ok(_) => output.note("First start: shader preparation failed; the game compiles its pipelines itself"),
            Err(error) => output.note(format!(
                "First start: shader preparation failed ({error:#}); the game compiles its pipelines itself"
            )),
        }
        Ok(())
    }

    fn execute(&self, mut command: Command, output: &mut Output, minimize_window: bool) -> Result<RunReport> {
        let mut active = self.active.lock().unwrap();
        ensure!(!active.cancelled, "Operation canceled");
        let mut child = command.spawn().context("Starting vodka.exe")?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        active.child = Some(child);
        drop(active);

        if output.status.kind == Kind::Play {
            output.message("Game running");
            if minimize_window {
                if let Some(window) = output.app.get_webview_window("main") {
                    let _ = window.minimize();
                }
            }
        } else if !output.status.message.starts_with("Translating") {
            output.message("Preparing shaders");
        }
        let (send, receive) = mpsc::channel();
        let error_send = send.clone();
        thread::spawn(move || read_lines(stdout, "stdout", send));
        thread::spawn(move || read_lines(stderr, "stderr", error_send));
        let mut unknown_prepare = false;
        let mut panic: Option<String> = None;
        let mut fault: Vec<String> = Vec::new();
        let mut exit = None;
        let mut disconnected = false;
        let mut exited_at = None;
        while exit.is_none() || !disconnected {
            let mut lines = Vec::new();
            match receive.recv_timeout(Duration::from_millis(60)) {
                Ok(line) => lines.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => disconnected = true,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            for _ in 0..255 {
                match receive.try_recv() {
                    Ok(line) => lines.push(line),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            let mut update = None;
            for line in &lines {
                let lower = line.text.to_ascii_lowercase();
                if panic.is_none()
                    && let Some(at) = lower.find("panicked at ")
                {
                    panic = Some(line.text[at..].trim().to_owned());
                }
                if (fault.is_empty() && lower.contains("larp: unhandled exception"))
                    || (!fault.is_empty() && fault.len() < 4 && lower.trim_start().starts_with("title said:"))
                {
                    fault.push(line.text.trim().trim_start_matches("larp: ").to_owned());
                }
                unknown_prepare |= lower.contains("prepare-shaders")
                    && (lower.contains("unrecognized subcommand")
                        || lower.contains("unknown command")
                        || lower.contains("unexpected argument")
                        || lower.contains("unknown subcommand"));
                if output.status.kind == Kind::Shaders {
                    if let Some((done, total)) = progress(&line.text) {
                        output.status.done = Some(done);
                        output.status.total = Some(total);
                        update = Some(line.text.clone());
                    } else if lower.starts_with("containers ") || lower.starts_with("programs ") {
                        update = Some(line.text.clone());
                    }
                }
            }
            if !lines.is_empty() {
                output.lines(&lines);
            }
            if let Some(message) = update {
                output.message(message);
            }
            if exit.is_none() {
                exit = self
                    .active
                    .lock()
                    .unwrap()
                    .child
                    .as_mut()
                    .unwrap()
                    .try_wait()?;
                if exit.is_some() {
                    exited_at = Some(Instant::now());
                }
            }
            if exited_at.is_some_and(|time| time.elapsed() > Duration::from_secs(1)) {
                break;
            }
            if disconnected && exit.is_none() {
                thread::sleep(Duration::from_millis(60));
            }
        }
        self.active.lock().unwrap().child = None;
        Ok(RunReport {
            exit: exit.unwrap(),
            unknown_prepare,
            compatibility_mode: false,
            panic,
            fault,
        })
    }
}

/// Whether Play prepares shaders first ([`Runner::prepare_first_start`]):
/// on a fresh install (no translated shaders in the cache yet; prepared, the
/// first start reached the world in under a minute instead of compiling
/// there for 10-15), or when the release ships
/// `pipelines-list/created-pipelines.bin` beside vodka.exe and the cache has
/// not taken it yet. Either holds once.
fn first_start_prepare(root: &Path, cache_dir: &Path) -> bool {
    let fresh = !cache_dir.join("shaders").is_dir();
    let list = root.join("pipelines-list").join("created-pipelines.bin").is_file()
        && !cache_dir.join("pipelines").join("created-pipelines.bin").exists();
    fresh || list
}

/// In the launcher's logs folder after a Play that ended with a GPU device
/// reset, so the next Play is a safe start ([`apply_safe_start`]). That Play
/// takes it ([`take_safe_start`]), however it ends; the saved settings are
/// never changed.
const SAFE_START_MARKER: &str = "logs/safe-next-start";

/// Whether this Play is a safe start: the marker is there. It is removed as
/// it is read, so the safe start is one start only. It used to be removed
/// only by a Play that exited cleanly, and a safe start stopped from the
/// launcher, or ended by anything other than a device reset, kept it: frame
/// generation then stayed off on every later start, at half the shown FPS.
fn take_safe_start(marker: &Path) -> bool {
    if !marker.is_file() {
        return false;
    }
    let _ = fs::remove_file(marker);
    true
}

/// Written after the launcher pulls an update (or detects a version change on
/// startup), so the next Play forces `prepare-shaders --pipelines` to finish
/// before starting the game. Removed once shader preparation succeeds.
pub const UPDATE_RECOMPILE_MARKER: &str = "logs/recompile-after-update";

/// Tracks the last launcher version whose shader/pipeline cache was initialized,
/// so upgrades from older launchers (or manual zip updates) also clear stale
/// caches and force recompilation once.
const LAST_VERSION_MARKER: &str = "logs/last-launcher-version";

/// Deletes only the translated shader and compiled pipeline caches under
/// `cache_dir`, preserving DirectStorage (`dstorage/`) and relocated game
/// image (`images/`) caches.
pub fn clear_shader_and_pipeline_cache(cache_dir: &Path) {
    if cache_dir.as_os_str().is_empty() {
        return;
    }
    for sub in ["shaders", "pipelines"] {
        let dir = cache_dir.join(sub);
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

/// Clears cached shaders and compiled pipelines and marks that the next Play
/// must recompile them before launching the game.
pub fn mark_recompile_after_update(base: &Path, cache_dir: &Path, version: &str) {
    clear_shader_and_pipeline_cache(cache_dir);
    let _ = fs::create_dir_all(base.join("logs"));
    let _ = fs::write(base.join(UPDATE_RECOMPILE_MARKER), format!("{version}\n"));
    let _ = fs::write(base.join(LAST_VERSION_MARKER), format!("{version}\n"));
}

/// Checks whether the launcher version changed since the last run. If so (or if
/// upgrading from an older launcher with an existing shader/pipeline cache),
/// clears stale shader/pipeline caches once and marks the next Play to force
/// recompilation. Returns `true` if a recompile was triggered.
pub fn check_version_change(base: &Path, cache_dir: &Path, current_version: &str) -> bool {
    let version_path = base.join(LAST_VERSION_MARKER);
    let recorded = fs::read_to_string(&version_path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    match recorded.as_deref() {
        Some(prev) if prev == current_version => false,
        Some(_) => {
            mark_recompile_after_update(base, cache_dir, current_version);
            true
        }
        None => {
            let has_existing_cache = !cache_dir.as_os_str().is_empty()
                && (cache_dir.join("shaders").exists() || cache_dir.join("pipelines").exists());
            if has_existing_cache {
                mark_recompile_after_update(base, cache_dir, current_version);
                true
            } else {
                let _ = fs::create_dir_all(base.join("logs"));
                let _ = fs::write(&version_path, format!("{current_version}\n"));
                false
            }
        }
    }
}

/// DXGI_ERROR_DEVICE_REMOVED (0x887A0005), DEVICE_HUNG (0x887A0006) and
/// DRIVER_INTERNAL_ERROR (0x887A0020): the exits a safe start answers.
fn device_lost(code: Option<i32>) -> bool {
    matches!(code.map(|raw| raw as u32), Some(0x887A_0005 | 0x887A_0006 | 0x887A_0020))
}

/// One start with frame generation and Anti-Lag off, by their variables
/// (which win over settings.ini), so the saved settings stay as they are.
/// Crash-adaptive start after port-gellhorn's idea (624ae4b).
fn apply_safe_start(child: &mut Command) {
    child
        .env("LARP_FRAME_GENERATION", "off")
        .env("LARP_ANTI_LAG", "off");
}

fn read_recent_crash_tail(root: &Path, data_dir: &Path) -> String {
    let mut candidates = Vec::new();
    if !data_dir.as_os_str().is_empty() {
        candidates.push(data_dir.join("7952987A").join("crashes.log"));
    }
    if let Ok(default_dir) = config::data_dir(root) {
        candidates.push(default_dir.join("7952987A").join("crashes.log"));
    }
    let Some(path) = candidates.into_iter().find(|p| p.is_file()) else {
        return String::new();
    };
    let Ok(meta) = fs::metadata(&path) else {
        return String::new();
    };
    if let Ok(modified) = meta.modified()
        && modified.elapsed().is_ok_and(|age| age > Duration::from_secs(120))
    {
        return String::new();
    }
    let Ok(text) = fs::read_to_string(&path) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(24);
    lines[start..].join("\n")
}

fn diagnose_exit(kind: Kind, report: &RunReport, root: &Path, data_dir: &Path) -> String {
    if let Some(panic) = &report.panic {
        return diagnose_panic(kind, report.exit.code(), panic);
    }
    let mut tail = read_recent_crash_tail(root, data_dir);
    for line in &report.fault {
        tail.push('\n');
        tail.push_str(line);
    }
    diagnose_exit_code(kind, report.exit.code(), &tail)
}

/// VODKA stopped on an internal error of its own (a Rust panic). Those also
/// end with 0xC0000409 (a panic on a thread that cannot unwind) or exit code
/// 101, which must not be reported as a memory, pagefile or GPU problem.
fn diagnose_panic(kind: Kind, code: Option<i32>, panic: &str) -> String {
    let code = code.map(|raw| format!(" ({:#010x})", raw as u32)).unwrap_or_default();
    let mut at: String = panic.chars().take(160).collect();
    if at.len() < panic.len() {
        at.push('…');
    }
    format!(
        "{} stopped on an internal VODKA error{code}: {at}. Update VODKA to the latest version; if it still happens, report it on GitHub with your logs (Console → Open Logs Folder).",
        kind.label()
    )
}

fn diagnose_exit_code(kind: Kind, code: Option<i32>, crash_tail: &str) -> String {
    let Some(raw) = code else {
        return format!("{} ended unexpectedly", kind.label());
    };
    let hex = raw as u32;
    let lower = crash_tail.to_ascii_lowercase();
    if lower.contains("os error 1455")
        || lower.contains("paging file is too small")
        || lower.contains("llvm error: out of memory")
    {
        return "Windows ran out of virtual memory / pagefile (os error 1455): Your Windows commit limit was exhausted. Set the Windows pagefile to System Managed (with 20+ GB free on your Windows drive), close heavy background apps, and restart Windows.".into();
    }
    match hex {
        0xC000_0005 if kind == Kind::Shaders => {
            "Shader preparation crashed (0xC0000005). Click Prepare Shaders again: finished shaders are kept, so it continues where it stopped. If it keeps crashing, update your GPU driver, set your Windows pagefile to System Managed, and close other heavy apps.".into()
        }
        0xC000_0005 => {
            if lower.contains("+0x2215c35") || lower.contains("+0x23cf683") {
                "30-Second Hang Watchdog (0xC0000005): A game frame or shader/pipeline compile stalled for over 30s. Click Play again — compiled shaders are already saved. If it happens mid-game, close heavy background apps and check crashes.log.".into()
            } else if lower.contains("amdxc64.dll") {
                "Crash (0xC0000005 in AMD shader compiler): Update your AMD Radeon driver, delete the cache folder, and try Series S.".into()
            } else if lower.contains("larp-image-") {
                "Crash (0xC0000005 inside game code): Check that your Windows pagefile is System Managed (at least 2x RAM) and verify your game .rpf files are not corrupted.".into()
            } else {
                "Crash (0xC0000005 access violation): Try turning Frame Generation off, ensure the Windows pagefile is System Managed, and check crashes.log in Open Logs Folder.".into()
            }
        }
        0x887A_0005 | 0x887A_0006 => {
            "GPU Driver Reset / Device Removed (0x887A0005/6): A known AMD issue we are working on: start the game again (compiled shaders are kept). Turn frame generation off, keep the AMD driver up to date, and on 8 GB cards use Series S and close browsers/overlays. Please send crashes.log and the newest boot-*.err in a GitHub issue.".into()
        }
        0xC000_0409 => {
            "Out of GPU memory / pagefile or wrong GPU selected (0xC0000409): select the AMD/Strix GPU, use the Series S preset, and ensure the Windows/Wine pagefile or commit limit is large enough.".into()
        }
        0x8000_0003 => {
            if lower.contains("+0x3e42541") {
                "Game Assertion (0x80000003): Missing data\\ttdb\\graphics\\ttdb_graphics.ttpf in your game folder. Re-verify your game dump.".into()
            } else if lower.contains("+0x2237178") || lower.contains("+0x2237320") {
                "Game Assertion (0x80000003): Missing or corrupted appdata0.rpf. Ensure the game executable is in the same folder as your .rpf files.".into()
            } else if lower.contains("+0x2219650") {
                "Game Assertion (0x80000003): Series S does not support Native/DLAA upscaler mode. Set Upscaler Mode to Quality or Performance.".into()
            } else if lower.contains("+0x1ce6e13") || lower.contains("+0x29defb1") {
                "Game Assertion (0x80000003): Corrupted or truncated .rpf archive in your game folder. Re-copy your game files.".into()
            } else if lower.contains("+0x2215c35") || lower.contains("+0x23cf683") {
                "30-Second Hang Watchdog (0x80000003): First-time shader/pipeline compile took over 30s. Simply click Play again — compiled shaders are already saved!".into()
            } else {
                "Game Assertion / Breakpoint (0x80000003): Check data\\7952987A\\crashes.log for the +0x offset, or verify your game files.".into()
            }
        }
        0xE06D_7363 => diagnose_cpp_exception(kind, crash_tail),
        78 => {
            "Unsupported GPU (exit 78): Your GPU does not support DirectX 12 Hardware Ray Tracing (DXR), which the game requires (RDNA 2 / RX 6000-series or newer).".into()
        }
        _ => format!("{} ended with exit code {raw} ({hex:#010x})", kind.label()),
    }
}

/// An unhandled C++ exception (0xE06D7363): thrown by the game or by a graphics
/// component (driver, upscaler, frame generation). VODKA's crash line names
/// what was thrown; it is shown, with a hint for the causes it points to.
fn diagnose_cpp_exception(kind: Kind, crash_tail: &str) -> String {
    let lower = crash_tail.to_ascii_lowercase();
    let thrown = crash_tail
        .lines()
        .find(|l| l.contains("0xe06d7363") || l.contains("0xE06D7363"))
        .and_then(|l| l.split_once("(C++ "))
        .map(|(_, rest)| rest.trim_end_matches(')').trim_end_matches(" thrown").to_owned());
    let said = crash_tail
        .lines()
        .filter_map(|l| l.trim().strip_prefix("title said:"))
        .map(str::trim)
        .find(|l| !l.is_empty());
    let mut message = format!(
        "{} stopped on an error the game or a graphics component did not handle (0xE06D7363)",
        kind.label()
    );
    if let Some(said) = said {
        let said: String = said.chars().take(140).collect();
        message.push_str(&format!(": the game said \"{said}\""));
    } else if let Some(thrown) = thrown {
        message.push_str(&format!(" ({thrown})"));
    }
    message.push_str(". ");
    let hint = if lower.contains("887a0005") || lower.contains("887a0006") || lower.contains("887a0007") {
        "The GPU driver reset: start the game again (compiled shaders are kept), keep frame generation off, update the AMD driver, use Series S on 8 GB cards, and close browsers and overlays."
    } else if lower.contains("d3d12 xdxr error") || lower.contains("887e0003") {
        "Direct3D 12 could not start: the D3D12 folder beside vodka.exe holds another version of the Agility SDK (0x887E0003). Open Runtimes, select Direct3D 12 Agility SDK and reinstall it (or delete the D3D12 folder and press Install All). Also set vodka.exe to the high-performance GPU in Windows Graphics Settings and close overlays (RivaTuner/MSI Afterburner)."
    } else if lower.contains("8007000e") || lower.contains("bad_alloc") || lower.contains("out of memory") {
        "Windows ran out of memory: set your pagefile to System Managed and close other heavy apps."
    } else if lower.contains("amd_fidelityfx") {
        "It came from the FSR/FFX path: turn Frame Generation off and update the GPU driver."
    } else {
        "Update your AMD driver, try with Frame Generation off, and click Play again. If it keeps happening, report it on GitHub with your logs (Console -> Open Logs Folder)."
    };
    message.push_str(hint);
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpp_exceptions_show_what_was_thrown() {
        let tail = "unhandled exception 0xe06d7363 at KERNELBASE.dll+0xc569a (C++ .J = 0x887e0003 thrown)\ntitle said: D3D12 XDXR Error:";
        let message = diagnose_exit_code(Kind::Play, Some(0xE06D_7363_u32 as i32), tail);
        assert!(message.contains("0xE06D7363"), "{message}");
        assert!(message.contains("reinstall it"), "{message}");
        assert!(message.contains("D3D12 XDXR Error:"), "{message}");
        let message = diagnose_exit_code(Kind::Play, Some(0xE06D_7363_u32 as i32), "");
        assert!(message.contains("Update your AMD driver"), "{message}");
        assert!(!message.contains("exit code"), "{message}");
    }

    #[test]
    fn only_device_resets_ask_for_a_safe_start() {
        for code in [0x887A_0005u32, 0x887A_0006, 0x887A_0020] {
            assert!(device_lost(Some(code as i32)), "{code:#x}");
        }
        for code in [0u32, 1, 0xC000_0005, 0x887A_0007, 0xC000_0409] {
            assert!(!device_lost(Some(code as i32)), "{code:#x}");
        }
        assert!(!device_lost(None));
    }

    #[test]
    fn a_safe_start_is_one_start_however_it_ends() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join(SAFE_START_MARKER);
        assert!(!take_safe_start(&marker), "no marker, no safe start");
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, b"gpu device reset\n").unwrap();
        assert!(take_safe_start(&marker));
        assert!(!marker.exists(), "taken as it is read, before the run ends");
        assert!(!take_safe_start(&marker), "the start after it uses the settings again");
    }

    #[test]
    fn shader_prepare_crashes_get_their_own_advice() {
        let message = diagnose_exit_code(Kind::Shaders, Some(0xC000_0005_u32 as i32), "");
        assert!(message.contains("Prepare Shaders again"), "{message}");
        assert!(!message.contains("frame generation"), "{message}");
    }

    #[test]
    fn panics_are_not_reported_as_memory_problems() {
        let text = diagnose_panic(
            Kind::Shaders,
            Some(101),
            "panicked at crates\\larp-shader\\src\\emit\\bitcode\\opt.rs:4211:27:",
        );
        assert!(text.contains("internal VODKA error (0x00000065)"));
        assert!(text.contains("opt.rs:4211"));
        assert!(!text.contains("memory"));
    }

    #[test]
    fn the_first_play_with_a_shipped_list_prepares_once() {
        let root = std::env::temp_dir().join(format!("vodka-first-start-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (exe_dir, cache) = (root.join("vodka"), root.join("cache"));
        fs::create_dir_all(exe_dir.join("pipelines-list")).unwrap();
        assert!(first_start_prepare(&exe_dir, &cache), "a fresh install prepares");
        fs::create_dir_all(cache.join("shaders")).unwrap();
        assert!(!first_start_prepare(&exe_dir, &cache), "no shipped list, shaders there");
        fs::write(exe_dir.join("pipelines-list").join("created-pipelines.bin"), b"VICPSOS1").unwrap();
        assert!(first_start_prepare(&exe_dir, &cache));
        fs::create_dir_all(cache.join("pipelines")).unwrap();
        fs::write(cache.join("pipelines").join("created-pipelines.bin"), b"VICPSOS1").unwrap();
        assert!(!first_start_prepare(&exe_dir, &cache), "the cache took the list");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shader_progress_accepts_both_cli_formats() {
        assert_eq!(progress("PROGRESS 4/12 compiling"), Some((4, 12)));
        assert_eq!(
            progress("programs     59 translated of 60 (600 IR instructions)"),
            Some((59, 60))
        );
        assert_eq!(progress("PROGRESS 0/0"), None);
        assert_eq!(progress("containers   10 (1 duplicates skipped)"), None);
    }

    /// Every `"LARP_*"` key literal in `prepare_command`'s source, so a key added there later
    /// without adding it to [`MANAGED_LARP_ENV_KEYS`] fails this test.
    fn prepare_command_literal_keys() -> Vec<String> {
        let source = include_str!("process.rs");
        let start = source.find("fn prepare_command(").expect("prepare_command in process.rs");
        // (up to its closing brace, the first line that is only `}`, whatever the line endings)
        let mut keys = Vec::new();
        let mut closed = false;
        for line in source[start..].lines() {
            if line.trim_end() == "}" {
                closed = true;
                break;
            }
            let mut rest = line;
            while let Some(at) = rest.find("\"LARP_") {
                let tail = &rest[at + 1..];
                let end = tail.find('"').expect("closing quote");
                keys.push(tail[..end].to_owned());
                rest = &tail[end + 1..];
            }
        }
        assert!(closed, "end of prepare_command");
        keys
    }

    #[test]
    fn every_key_prepare_command_sets_is_managed() {
        let literals = prepare_command_literal_keys();
        // (a sanity check that the scan found the body: these are set on every launch)
        for key in ["LARP_LOG", "LARP_GAME_DIR", "LARP_RT", "LARP_NO_TEARING", "LARP_FSR_PATH"] {
            assert!(literals.iter().any(|k| k == key), "{key} not found in prepare_command");
        }
        for key in &literals {
            assert!(is_managed_larp_env(key), "{key} is set by prepare_command but not managed");
        }
        for def in SETTINGS {
            if let Some(key) = def.env {
                assert!(is_managed_larp_env(&key.to_ascii_uppercase()), "SETTINGS env key {key} not managed");
            }
        }

        // And what a launch with every optional key turned on really sets.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("launcher");
        let game = temp.path().join("game");
        config::write_test_title(&game, b"exe");
        let mut config = Config {
            paths: config::Paths {
                game_dir: game,
                larp_exe: root.join("vodka.exe"),
                data_dir: temp.path().join("data"),
                cache_dir: temp.path().join("cache"),
                ..Default::default()
            },
            ..Default::default()
        };
        let launch = &mut config.launch;
        launch.resolution = "1920x1080".into();
        launch.ultimate_edition = true;
        launch.allow_tearing = false;
        launch.ds_triggers = false;
        launch.ds_haptics = false;
        launch.ds_trigger_strength = "weak".into();
        launch.ds_lightbar = "off".into();
        launch.mip_bias = Some(-0.5);
        launch.kept_mips_mb = Some(1024);
        launch.dstorage_cache_gb = Some(4);
        launch.pipeline_workers = Some(12);
        fs::create_dir_all(root.join("shader-replace")).unwrap();
        let child = prepare_command(&config, &root, Kind::Play).unwrap();
        let set: Vec<String> = child
            .get_envs()
            .filter(|(_, value)| value.is_some())
            .map(|(key, _)| key.to_string_lossy().to_ascii_uppercase())
            .filter(|key| key.starts_with("LARP_"))
            .collect();
        for key in [
            "LARP_RESOLUTION",
            "LARP_NO_TEARING",
            "LARP_MIP_BIAS",
            "LARP_KEPT_MIPS_MB",
            "LARP_DSTORAGE_CACHE_GB",
            "LARP_PIPELINE_WORKERS",
        ] {
            assert!(set.iter().any(|k| k == key), "{key} not set by the test launch");
        }
        for key in &set {
            assert!(is_managed_larp_env(key), "{key} is set by prepare_command but not managed");
        }
    }

    #[test]
    fn unmanaged_larp_overrides_pass_through() {
        for key in [
            "LARP_SL_BUFFERS",
            "LARP_RT_FAST_TRACE",
            "LARP_SLFG_NO_CAMERA",
            "LARP_SHADER_OPT",
            "LARP_MODS_DIR",
        ] {
            assert!(!is_managed_larp_env(key), "{key} is a user override and must not be cleared");
        }
        // (a managed key matches whatever case the variable was set in)
        assert!(is_managed_larp_env("LARP_RESOLUTION"));
        assert!(is_managed_larp_env("LARP_CACHE_DIR"));
        assert!(is_managed_larp_env("LARP_PIPELINE_WORKERS"));
        assert!(is_managed_larp_env("LARP_NO_MODS"));
        assert!(is_managed_larp_env("LARP_SCRIPT_HOOKS"));
    }

    #[test]
    fn update_recompile_clears_only_shader_and_pipeline_caches() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("base");
        let cache = temp.path().join("cache");
        for sub in ["shaders", "pipelines", "dstorage", "images"] {
            let dir = cache.join(sub);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("file.bin"), b"data").unwrap();
        }

        mark_recompile_after_update(&base, &cache, "1.3.4");

        assert!(!cache.join("shaders").exists(), "shaders cache must be cleared");
        assert!(!cache.join("pipelines").exists(), "pipelines cache must be cleared");
        assert!(cache.join("dstorage").join("file.bin").is_file(), "dstorage cache must be kept");
        assert!(cache.join("images").join("file.bin").is_file(), "images cache must be kept");
        assert!(base.join(UPDATE_RECOMPILE_MARKER).is_file());
        assert_eq!(
            fs::read_to_string(base.join(LAST_VERSION_MARKER)).unwrap().trim(),
            "1.3.4"
        );
    }

    #[test]
    fn version_change_triggers_recompile_once_and_preserves_partial_progress() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("base");
        let cache = temp.path().join("cache");

        // Fresh install without existing cache: records version without forcing update recompile.
        assert!(!check_version_change(&base, &cache, "1.3.4"));
        assert!(!base.join(UPDATE_RECOMPILE_MARKER).exists());

        // Simulate compiled shaders & pipelines on 1.3.4.
        fs::create_dir_all(cache.join("shaders")).unwrap();
        fs::create_dir_all(cache.join("pipelines")).unwrap();
        fs::write(cache.join("shaders").join("a.bin"), b"old").unwrap();

        // Same version restart: does not clear or force recompile.
        assert!(!check_version_change(&base, &cache, "1.3.4"));
        assert!(cache.join("shaders").join("a.bin").is_file());

        // New version 1.3.5: clears cache and sets marker.
        assert!(check_version_change(&base, &cache, "1.3.5"));
        assert!(!cache.join("shaders").exists());
        assert!(!cache.join("pipelines").exists());
        assert!(base.join(UPDATE_RECOMPILE_MARKER).is_file());

        // Partial progress on 1.3.5 before recompile finishes: restarting 1.3.5 keeps it.
        fs::create_dir_all(cache.join("shaders")).unwrap();
        fs::write(cache.join("shaders").join("partial.bin"), b"new").unwrap();
        assert!(!check_version_change(&base, &cache, "1.3.5"));
        assert!(cache.join("shaders").join("partial.bin").is_file());
        assert!(base.join(UPDATE_RECOMPILE_MARKER).is_file());

        // Upgrade from older pre-marker launcher (no LAST_VERSION_MARKER, but cache exists).
        let _ = fs::remove_file(base.join(LAST_VERSION_MARKER));
        let _ = fs::remove_file(base.join(UPDATE_RECOMPILE_MARKER));
        assert!(check_version_change(&base, &cache, "1.3.5"));
        assert!(!cache.join("shaders").exists());
        assert!(base.join(UPDATE_RECOMPILE_MARKER).is_file());
    }

    #[test]
    fn custom_env_is_passed_to_command_and_overrides_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("bin");
        let game = dir.path().join("game");
        fs::create_dir_all(root.join("shader-replace")).unwrap();
        fs::write(root.join("shader-replace").join("dummy.dxil"), b"dxil").unwrap();
        fs::create_dir_all(&game).unwrap();
        let exe = root.join("vodka.exe");
        fs::write(&exe, b"").unwrap();
        config::write_test_title(&game, b"");

        let mut config = Config::initial(dir.path());
        config.paths.game_dir = game;
        config.paths.larp_exe = exe;
        config
            .launch
            .custom_env
            .insert("LARP_D3D12_DRED".into(), "1".into());
        config
            .launch
            .custom_env
            .insert("LARP_PERF_OVERLAY".into(), "1".into());

        let child = prepare_command(&config, &root, Kind::Play).unwrap();
        let envs: std::collections::HashMap<_, _> = child
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(envs.get("LARP_D3D12_DRED").map(String::as_str), Some("1"));
        assert_eq!(envs.get("LARP_PERF_OVERLAY").map(String::as_str), Some("1"));
    }

    #[test]
    fn diagnostic_mode_sets_verbose_env_only_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("bin");
        let game = dir.path().join("game");
        fs::create_dir_all(root.join("shader-replace")).unwrap();
        fs::write(root.join("shader-replace").join("dummy.dxil"), b"dxil").unwrap();
        fs::create_dir_all(&game).unwrap();
        let exe = root.join("vodka.exe");
        fs::write(&exe, b"").unwrap();
        config::write_test_title(&game, b"");

        let mut config = Config::initial(dir.path());
        config.paths.game_dir = game;
        config.paths.larp_exe = exe;

        let normal = prepare_command(&config, &root, Kind::Play).unwrap();
        let normal_envs: std::collections::HashMap<_, _> = normal
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(normal_envs.get("LARP_LOG").map(String::as_str), Some("info"));
        assert_eq!(normal_envs.get("RUST_BACKTRACE").map(String::as_str), Some("1"));
        assert!(!normal_envs.contains_key("LARP_DIAGNOSTIC"));
        assert!(!normal_envs.contains_key("LARP_D3D12_DRED"));
        assert!(!normal_envs.contains_key("LARP_D3D12_DEBUG"));

        config.launch.diagnostic_mode = true;
        let diag = prepare_command(&config, &root, Kind::Play).unwrap();
        let diag_envs: std::collections::HashMap<_, _> = diag
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        assert_eq!(diag_envs.get("LARP_DIAGNOSTIC").map(String::as_str), Some("1"));
        assert_eq!(diag_envs.get("LARP_LOG").map(String::as_str), Some("info,larp=debug"));
        assert_eq!(diag_envs.get("LARP_D3D12_DRED").map(String::as_str), Some("1"));
        assert_eq!(diag_envs.get("LARP_D3D12_DEBUG").map(String::as_str), Some("1"));
        assert_eq!(diag_envs.get("LARP_STALL_S").map(String::as_str), Some("10"));
        assert_eq!(diag_envs.get("RUST_BACKTRACE").map(String::as_str), Some("full"));
        assert!(diag_envs.contains_key("LARP_CRASH_LOG"));
    }
}
