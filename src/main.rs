//! music-converter: CLI/TUI tool that mirrors a FLAC library as MP3 using ffmpeg.
//!
//! Core flow:
//! 1) Scan the source library and build a plan.
//! 2) Convert or copy only what is needed.
//! 3) Optionally delete extras from the target.
//! 4) Save last-used settings for the next run.

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use eframe::egui;
use rfd::FileDialog;
use indicatif::{ProgressBar, ProgressStyle};
use parking_lot::Mutex;
use rayon::prelude::*;
use ratatui::{
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Gauge, List, ListItem, ListState, Paragraph},
    Terminal,
};
use std::{
    collections::{HashSet, VecDeque},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, SystemTime},
};
use walkdir::WalkDir;

/// Command-line arguments. Most values map 1:1 to Config.
#[derive(Parser, Debug)]
#[command(author, version, about)]
struct Args {
    /// Source FLAC library root.
    #[arg(long)]
    source: Option<PathBuf>,
    /// Target MP3 library root.
    #[arg(long)]
    target: Option<PathBuf>,
    /// Enable TUI mode.
    #[arg(long, default_value_t = false)]
    tui: bool,
    /// Enable GUI mode.
    #[arg(long, default_value_t = false)]
    gui: bool,
    /// Dry-run (plan only).
    #[arg(long, default_value_t = false)]
    dry_run: bool,
    /// Delete files/folders in target that are not in source.
    #[arg(long, default_value_t = true)]
    delete: bool,
    /// Skip confirmation prompts.
    #[arg(long, default_value_t = false)]
    yes: bool,
    /// Number of parallel conversion threads.
    #[arg(long, default_value_t = default_threads())]
    threads: usize,
    /// Path to ffmpeg binary.
    #[arg(long, default_value = "ffmpeg")]
    ffmpeg: PathBuf,
    /// Overwrite cover.jpg files already present in target.
    #[arg(long, default_value_t = false)]
    overwrite_covers: bool,
    /// JPEG quality for cover re-encode (2=high, 31=low).
    #[arg(long, default_value_t = 4)]
    cover_quality: u8,
    /// Print cover resize debug info.
    #[arg(long, default_value_t = false)]
    debug_covers: bool,
    /// Set MP3 artist tag from the FLAC album artist tag.
    #[arg(long, default_value_t = false)]
    artist_from_album_artist: bool,
    /// Update tags without re-encoding existing MP3 files.
    #[arg(long, default_value_t = false)]
    tags_only: bool,
    /// Show interactive TUI option selector before running.
    #[arg(long, default_value_t = false)]
    interactive: bool,
    /// Skip interactive TUI option selector.
    #[arg(long, default_value_t = false)]
    no_interactive: bool,
}

/// A single FLAC->MP3 conversion job.
#[derive(Clone, Debug)]
struct Job {
    src: PathBuf,
    dst: PathBuf,
}

/// A single cover copy/resize job.
#[derive(Clone, Debug)]
struct CopyJob {
    src: PathBuf,
    dst: PathBuf,
}

/// A metadata-only update job (no audio re-encode).
#[derive(Clone, Debug)]
struct TagJob {
    src: PathBuf,
    dst: PathBuf,
}

/// A batch of work computed from the filesystem scan.
#[derive(Debug)]
struct Plan {
    jobs: Vec<Job>,
    copy_jobs: Vec<CopyJob>,
    tag_jobs: Vec<TagJob>,
    deletions: Vec<PathBuf>,
    source_dirs: HashSet<PathBuf>,
}

/// Results summary from one run.
#[derive(Default, Debug)]
struct Summary {
    converted: usize,
    copied: usize,
    tags_updated: usize,
    failed: usize,
    deleted: usize,
}

/// Persisted settings stored on disk between runs.
#[derive(Default, Debug)]
struct Settings {
    source: Option<PathBuf>,
    target: Option<PathBuf>,
    delete: Option<bool>,
    overwrite_covers: Option<bool>,
    debug_covers: Option<bool>,
    artist_from_album_artist: Option<bool>,
    tags_only: Option<bool>,
    cover_quality: Option<u8>,
    threads: Option<usize>,
}

fn main() -> Result<()> {
    let no_args = std::env::args_os().len() == 1;
    let settings = load_settings(&settings_path());
    let args = Args::parse();
    let config = normalize_args(args, no_args, &settings)?;

    if config.tui {
        run_tui(config, &settings)?;
    } else if config.gui {
        run_gui(config, &settings)?;
    } else {
        run_cli(config)?;
    }

    Ok(())
}

/// Runtime configuration after merging CLI args and persisted settings.
#[derive(Clone, Debug)]
struct Config {
    source: Option<PathBuf>,
    target: Option<PathBuf>,
    tui: bool,
    gui: bool,
    dry_run: bool,
    delete: bool,
    yes: bool,
    threads: usize,
    ffmpeg: PathBuf,
    overwrite_covers: bool,
    cover_quality: u8,
    debug_covers: bool,
    artist_from_album_artist: bool,
    tags_only: bool,
    interactive: bool,
}

/// Merge CLI args with settings and defaults.
/// When no args are provided, default to TUI with settings-backed values.
fn normalize_args(args: Args, no_args: bool, settings: &Settings) -> Result<Config> {
    if no_args {
        return Ok(Config {
            source: settings.source.clone(),
            target: settings.target.clone(),
            tui: false,
            gui: true,
            dry_run: false,
            delete: settings.delete.unwrap_or(true),
            yes: false,
            threads: settings
                .threads
                .unwrap_or_else(default_threads)
                .max(1),
            ffmpeg: args.ffmpeg,
            overwrite_covers: settings.overwrite_covers.unwrap_or(false),
            cover_quality: settings.cover_quality.unwrap_or(4).clamp(2, 31),
            debug_covers: settings.debug_covers.unwrap_or(false),
            artist_from_album_artist: settings.artist_from_album_artist.unwrap_or(false),
            tags_only: settings.tags_only.unwrap_or(false),
            interactive: if args.no_interactive { false } else { true },
        });
    }

    let source = match args.source {
        Some(path) => Some(
            canonicalize_existing(&path)
                .with_context(|| format!("Source path not found: {}", path.display()))?,
        ),
        None => None,
    };
    let target = match args.target {
        Some(path) => Some(to_abs(&path)?),
        None => None,
    };

    Ok(Config {
        source,
        target,
        tui: args.tui,
        gui: args.gui,
        dry_run: args.dry_run,
        delete: args.delete,
        yes: args.yes,
        threads: args.threads.max(1),
        ffmpeg: args.ffmpeg,
        overwrite_covers: args.overwrite_covers,
        cover_quality: args.cover_quality.clamp(2, 31),
        debug_covers: args.debug_covers,
        artist_from_album_artist: args.artist_from_album_artist,
        tags_only: args.tags_only,
        interactive: if args.no_interactive {
            false
        } else if args.interactive {
            true
        } else {
            args.tui
        },
    })
}

/// Canonicalize a path and fail if it does not exist.
fn canonicalize_existing(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).map_err(|err| anyhow!("{err}"))
}

/// Convert a path to absolute (without checking existence).
fn to_abs(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Ensure source and target are provided and valid.
fn require_paths(config: &Config) -> Result<(PathBuf, PathBuf)> {
    let source = config
        .source
        .clone()
        .ok_or_else(|| anyhow!("--source is required"))?;
    let target = config
        .target
        .clone()
        .ok_or_else(|| anyhow!("--target is required"))?;
    validate_paths(&source, &target)
}

/// Validate that source and target are distinct and not nested.
fn validate_paths(source: &Path, target: &Path) -> Result<(PathBuf, PathBuf)> {
    let source = canonicalize_existing(source)
        .with_context(|| format!("Source path not found: {}", source.display()))?;
    let target_abs = to_abs(target)?;
    // Normalize for safe comparison while keeping original paths for actual I/O.
    let source_norm = normalize_path(&source);
    let target_norm = normalize_path(&target_abs);

    let source_cmp = normalize_path_for_compare(&source_norm);
    let target_cmp = normalize_path_for_compare(&target_norm);

    if source_cmp == target_cmp {
        return Err(anyhow!("Target must be a separate folder (different from source)."));
    }
    if is_subpath(&source_cmp, &target_cmp) {
        return Err(anyhow!("Target must not be inside the source folder."));
    }
    if is_subpath(&target_cmp, &source_cmp) {
        return Err(anyhow!("Source must not be inside the target folder."));
    }
    Ok((source, target_abs))
}

/// Normalize path components (resolves "." and ".." in the string).
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            _ => out.push(component.as_os_str()),
        }
    }
    out
}

/// Normalize a path into a comparison-friendly string.
/// On Windows, comparison is case-insensitive and separator-normalized.
fn normalize_path_for_compare(path: &Path) -> String {
    let sep = std::path::MAIN_SEPARATOR;
    let mut text = path.to_string_lossy().to_string();
    #[cfg(windows)]
    {
        text = text.to_ascii_lowercase();
    }
    text = text.replace(['/', '\\'], &sep.to_string());
    let mut out = String::with_capacity(text.len());
    let mut prev_sep = false;
    for ch in text.chars() {
        let is_sep = ch == sep;
        if is_sep && prev_sep {
            continue;
        }
        out.push(ch);
        prev_sep = is_sep;
    }
    if out.len() > 1 && out.ends_with(sep) {
        out.pop();
    }
    out
}

/// True if child is a strict subpath of parent, or equal.
fn is_subpath(parent: &str, child: &str) -> bool {
    if parent == child {
        return true;
    }
    if !child.starts_with(parent) {
        return false;
    }
    let sep = std::path::MAIN_SEPARATOR;
    child
        .chars()
        .nth(parent.chars().count())
        .map(|ch| ch == sep)
        .unwrap_or(false)
}

/// Default thread count for parallel conversions.
fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

/// True if the path ends in ".flac" (case-insensitive).
fn is_flac(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("flac"))
        .unwrap_or(false)
}

/// True if the filename is exactly "cover.jpg" (case-insensitive).
fn is_cover(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case("cover.jpg"))
        .unwrap_or(false)
}

/// Build a plan by scanning the source and target libraries.
///
/// - Adds conversion jobs for stale/missing MP3 files.
/// - Adds copy jobs for stale/missing cover.jpg files.
/// - Marks extra target files for deletion.
fn build_plan(config: &Config) -> Result<Plan> {
    let (source, target) = require_paths(config)?;

    let mut jobs = Vec::new();
    let mut copy_jobs = Vec::new();
    let mut tag_jobs = Vec::new();
    let mut expected_files = HashSet::new();
    let mut source_dirs = HashSet::new();

    for entry in WalkDir::new(&source) {
        let entry = entry?;
        let path = entry.path();

        let rel = path.strip_prefix(&source)?;
        if entry.file_type().is_dir() {
            source_dirs.insert(rel.to_path_buf());
            continue;
        }

        if !entry.file_type().is_file() {
            continue;
        }

        if is_cover(path) {
            let target_path = target.join(rel);
            expected_files.insert(target_path.clone());

            let src_meta = fs::metadata(path)?;
            let src_mtime = src_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let needs_copy = if config.overwrite_covers {
                true
            } else {
                match fs::metadata(&target_path) {
                    Ok(meta) => meta.modified().unwrap_or(SystemTime::UNIX_EPOCH) < src_mtime,
                    Err(_) => true,
                }
            };

            if needs_copy {
                copy_jobs.push(CopyJob {
                    src: path.to_path_buf(),
                    dst: target_path,
                });
            }
            continue;
        }

        if !is_flac(path) {
            continue;
        }

        let target_path = target.join(rel).with_extension("mp3");
        expected_files.insert(target_path.clone());

        let src_meta = fs::metadata(path)?;
        let src_mtime = src_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);

        let needs_convert = match fs::metadata(&target_path) {
            Ok(meta) => meta.modified().unwrap_or(SystemTime::UNIX_EPOCH) < src_mtime,
            Err(_) => true,
        };

        if needs_convert {
            let target_exists = target_path.exists();
            if config.tags_only && target_exists {
                if config.artist_from_album_artist {
                    tag_jobs.push(TagJob {
                        src: path.to_path_buf(),
                        dst: target_path,
                    });
                }
            } else {
                jobs.push(Job {
                    src: path.to_path_buf(),
                    dst: target_path,
                });
            }
        }
    }

    let mut deletions = Vec::new();
    if target.exists() {
        for entry in WalkDir::new(&target) {
            let entry = entry?;
            if entry.file_type().is_file() {
                let path = entry.path().to_path_buf();
                if is_flac(&path) {
                    continue;
                }
                if !expected_files.contains(&path) {
                    deletions.push(path);
                }
            }
        }
    }

    Ok(Plan {
        jobs,
        copy_jobs,
        tag_jobs,
        deletions,
        source_dirs,
    })
}

/// Print a summary of planned work.
fn print_plan(plan: &Plan) {
    println!("Planned conversions: {}", plan.jobs.len());
    println!("Planned cover copies: {}", plan.copy_jobs.len());
    println!("Planned tag updates: {}", plan.tag_jobs.len());
    println!("Planned deletions: {}", plan.deletions.len());
}

/// Run the CLI flow (non-TUI).
fn run_cli(config: Config) -> Result<()> {
    let plan = build_plan(&config)?;
    if config.dry_run {
        print_plan(&plan);
        save_settings(&settings_path(), &config)?;
        return Ok(());
    }

    if plan.jobs.is_empty()
        && plan.copy_jobs.is_empty()
        && plan.tag_jobs.is_empty()
        && (!config.delete || plan.deletions.is_empty())
    {
        println!("Nothing to do.");
        return Ok(());
    }

    if config.delete && !plan.deletions.is_empty() && !config.yes {
        confirm_deletions(&plan.deletions)?;
    }

    let summary = execute_plan(&plan, &config, None, None)?;
    println!(
        "Done. Converted: {}, Tags updated: {}, Copied covers: {}, Deleted: {}, Failed: {}",
        summary.converted, summary.tags_updated, summary.copied, summary.deleted, summary.failed
    );

    if summary.failed > 0 {
        return Err(anyhow!("One or more conversions failed."));
    }

    save_settings(&settings_path(), &config)?;
    Ok(())
}

/// Ask for confirmation before deleting files.
fn confirm_deletions(deletions: &[PathBuf]) -> Result<()> {
    println!("About to delete {} files.", deletions.len());
    let preview = deletions.iter().take(10);
    for path in preview {
        println!("  {}", path.display());
    }
    if deletions.len() > 10 {
        println!("  ...");
    }
    print!("Proceed? [y/N]: ");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let answer = input.trim().to_ascii_lowercase();
    if answer != "y" && answer != "yes" {
        return Err(anyhow!("Aborted by user."));
    }
    Ok(())
}

/// Execute conversions, cover processing, and deletions.
/// Optionally receives a cancel flag that stops new work.
fn execute_plan(
    plan: &Plan,
    config: &Config,
    progress: Option<ProgressHandle>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Summary> {
    let (_, target) = require_paths(config)?;
    if !target.exists() {
        fs::create_dir_all(&target)?;
    }

    for rel in &plan.source_dirs {
        let dir = target.join(rel);
        fs::create_dir_all(dir)?;
    }

    let mut summary = Summary::default();

    if config.delete {
        for path in &plan.deletions {
            if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Ok(summary);
            }
            if let Err(err) = fs::remove_file(path) {
                eprintln!("Failed to delete {}: {err}", path.display());
            } else {
                summary.deleted += 1;
                if let Some(handle) = &progress {
                    handle.deletions_done.fetch_add(1, Ordering::Relaxed);
                    handle.push_event(format!("Deleted: {}", path.display()));
                }
            }
        }
        let mut protected = HashSet::new();
        for rel in &plan.source_dirs {
            protected.insert(target.join(rel));
        }
        remove_empty_dirs(&target, &protected)?;
    }

    if plan.copy_jobs.is_empty() && plan.jobs.is_empty() && plan.tag_jobs.is_empty() {
        return Ok(summary);
    }

    let errors = Arc::new(Mutex::new(Vec::new()));
    let conv_ok = Arc::new(AtomicUsize::new(0));
    let copy_ok = Arc::new(AtomicUsize::new(0));
    let tag_ok = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));

    let total_tasks = plan.jobs.len() + plan.copy_jobs.len() + plan.tag_jobs.len();
    let bar = progress
        .as_ref()
        .map(|handle| handle.progress.clone())
        .unwrap_or_else(|| ProgressBar::new(total_tasks as u64));
    bar.set_style(
        ProgressStyle::with_template("[{elapsed_precise}] {bar:40.cyan/blue} {pos}/{len}")
            .unwrap(),
    );

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(config.threads)
        .build()?;

    let ffmpeg = config.ffmpeg.clone();
    let artist_from_album_artist = config.artist_from_album_artist;
    let tags_only = config.tags_only;
    let ffprobe = ffprobe_path(&ffmpeg);
    let cover_quality = config.cover_quality;
    let debug_covers = config.debug_covers;
    // Shared cancel flag to stop starting new work.
    let cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    pool.install(|| {
        let conv_ok = conv_ok.clone();
        let copy_ok = copy_ok.clone();
        let tag_ok = tag_ok.clone();
        let failed = failed.clone();
        let cancel_copy = cancel.clone();
        let cancel_conv = cancel.clone();
        let cancel_tags = cancel.clone();

        plan.copy_jobs.par_iter().for_each(|job| {
            if cancel_copy.load(Ordering::Relaxed) {
                return;
            }
            match process_cover(job, &ffmpeg, &ffprobe, cover_quality, debug_covers) {
                Ok(Some(debug)) => {
                    if let Some(handle) = &progress {
                        handle.push_event(debug);
                    } else {
                        bar.println(debug);
                    }
                    copy_ok.fetch_add(1, Ordering::Relaxed);
                    if let Some(handle) = &progress {
                        handle.copied.fetch_add(1, Ordering::Relaxed);
                        handle.push_event(format!("Copied cover: {}", job.dst.display()));
                    }
                }
                Ok(None) => {
                    copy_ok.fetch_add(1, Ordering::Relaxed);
                    if let Some(handle) = &progress {
                        handle.copied.fetch_add(1, Ordering::Relaxed);
                        handle.push_event(format!("Copied cover: {}", job.dst.display()));
                    }
                }
                Err(err) => {
                    errors
                        .lock()
                        .push(format!("{} -> {}: {err}", job.src.display(), job.dst.display()));
                    failed.fetch_add(1, Ordering::Relaxed);
                    if let Some(handle) = &progress {
                        handle.failed.fetch_add(1, Ordering::Relaxed);
                        handle.push_event(format!("Failed: {}", job.dst.display()));
                    }
                }
            }
            bar.inc(1);
        });

        plan.jobs.par_iter().for_each(|job| {
            if cancel_conv.load(Ordering::Relaxed) {
                return;
            }
            if let Err(err) =
                convert_one(job, &ffmpeg, &ffprobe, artist_from_album_artist)
            {
                errors
                    .lock()
                    .push(format!("{} -> {}: {err}", job.src.display(), job.dst.display()));
                failed.fetch_add(1, Ordering::Relaxed);
                if let Some(handle) = &progress {
                    handle.failed.fetch_add(1, Ordering::Relaxed);
                    handle.push_event(format!("Failed: {}", job.dst.display()));
                }
            } else {
                conv_ok.fetch_add(1, Ordering::Relaxed);
                if let Some(handle) = &progress {
                    handle.completed.fetch_add(1, Ordering::Relaxed);
                    handle.push_event(format!("Converted: {}", job.dst.display()));
                }
            }
            bar.inc(1);
        });

        plan.tag_jobs.par_iter().for_each(|job| {
            if cancel_tags.load(Ordering::Relaxed) {
                return;
            }
            if tags_only && artist_from_album_artist {
                if let Err(err) = update_tags(job, &ffmpeg, &ffprobe) {
                    errors
                        .lock()
                        .push(format!("{} -> {}: {err}", job.src.display(), job.dst.display()));
                    failed.fetch_add(1, Ordering::Relaxed);
                    if let Some(handle) = &progress {
                        handle.failed.fetch_add(1, Ordering::Relaxed);
                        handle.push_event(format!("Failed: {}", job.dst.display()));
                    }
                } else {
                    tag_ok.fetch_add(1, Ordering::Relaxed);
                    if let Some(handle) = &progress {
                        handle.tags_updated.fetch_add(1, Ordering::Relaxed);
                        handle.push_event(format!("Tags updated: {}", job.dst.display()));
                    }
                }
            }
            bar.inc(1);
        });
    });

    bar.finish_and_clear();

    let errors = errors.lock();
    summary.failed = failed.load(Ordering::Relaxed);
    summary.converted = conv_ok.load(Ordering::Relaxed);
    summary.copied = copy_ok.load(Ordering::Relaxed);
    summary.tags_updated = tag_ok.load(Ordering::Relaxed);

    if !errors.is_empty() {
        for line in errors.iter().take(10) {
            eprintln!("{line}");
        }
        if errors.len() > 10 {
            eprintln!("... ({} more)", errors.len() - 10);
        }
    }

    Ok(summary)
}

/// Convert a single FLAC file to MP3 using ffmpeg.
fn convert_one(
    job: &Job,
    ffmpeg: &Path,
    ffprobe: &Path,
    artist_from_album_artist: bool,
) -> Result<()> {
    if let Some(parent) = job.dst.parent() {
        fs::create_dir_all(parent)?;
    }

    let src = normalize_ffmpeg_path(&job.src);
    let dst = normalize_ffmpeg_path(&job.dst);
    let mut cmd = Command::new(ffmpeg);
    cmd.stdout(Stdio::null())
        .stderr(Stdio::piped())
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-nostats")
        .arg("-y")
        .arg("-i")
        .arg(&src)
        .arg("-vn")
        .arg("-codec:a")
        .arg("libmp3lame")
        .arg("-qscale:a")
        .arg("0")
        .arg("-map_metadata")
        .arg("0")
        .arg("-id3v2_version")
        .arg("3");

    if artist_from_album_artist {
        if let Some((album_artist, album_artist_sort)) = album_artist_tags(&job.src, ffprobe) {
            cmd.arg("-metadata").arg(format!("artist={album_artist}"));
            if let Some(sort) = album_artist_sort {
                cmd.arg("-metadata").arg(format!("artistsort={sort}"));
            }
        }
    }

    let output = cmd.arg(&dst).output()
        .with_context(|| format!("Failed to run ffmpeg for {}", job.src.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.lines().next().unwrap_or("unknown error");
        return Err(anyhow!(
            "ffmpeg exited with status {} ({detail})",
            output.status
        ));
    }

    Ok(())
}

/// Update tags on an existing MP3 without re-encoding audio.
fn update_tags(job: &TagJob, ffmpeg: &Path, ffprobe: &Path) -> Result<()> {
    if let Some(parent) = job.dst.parent() {
        fs::create_dir_all(parent)?;
    }

    let src = normalize_ffmpeg_path(&job.dst);
    let dst = normalize_ffmpeg_path(&job.dst);
    let tmp = dst.with_extension("mp3.tmp");

    let (album_artist, album_artist_sort) = match album_artist_tags(&job.src, ffprobe) {
        Some(tags) => tags,
        None => return Ok(()),
    };

    let mut cmd = Command::new(ffmpeg);
    cmd.stdout(Stdio::null())
        .stderr(Stdio::piped())
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-nostats")
        .arg("-y")
        .arg("-i")
        .arg(&src)
        .arg("-c")
        .arg("copy")
        .arg("-map_metadata")
        .arg("0")
        .arg("-id3v2_version")
        .arg("3")
        .arg("-metadata")
        .arg(format!("artist={album_artist}"));

    if let Some(sort) = album_artist_sort {
        cmd.arg("-metadata").arg(format!("artistsort={sort}"));
    }

    let output = cmd.arg(&tmp).output()
        .with_context(|| format!("Failed to run ffmpeg for {}", job.dst.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.lines().next().unwrap_or("unknown error");
        return Err(anyhow!(
            "ffmpeg exited with status {} ({detail})",
            output.status
        ));
    }

    if dst.exists() {
        let _ = fs::remove_file(&dst);
    }
    fs::rename(&tmp, &dst)?;

    Ok(())
}

/// Read album artist tags with ffprobe to support artist/artist sort overrides.
fn album_artist_tags(src: &Path, ffprobe: &Path) -> Option<(String, Option<String>)> {
    let src = normalize_ffmpeg_path(src);
    let ffprobe = normalize_ffmpeg_path(ffprobe);
    let output = Command::new(ffprobe)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .arg("-v")
        .arg("error")
        .arg("-show_entries")
        .arg("format_tags=album_artist,albumartist,album_artist_sort,albumartistsort,albumartistsortorder,album_artist_sort_order")
        .arg("-of")
        .arg("default=nw=1")
        .arg(src)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut album_artist = None;
    let mut album_artist_sort = None;
    for line in text.lines() {
        let mut parts = line.splitn(2, '=');
        let key = parts.next()?.trim().to_ascii_lowercase();
        let value = parts.next()?.trim().to_string();
        if value.is_empty() {
            continue;
        }
        match key.as_str() {
            "album_artist" | "albumartist" => {
                if album_artist.is_none() {
                    album_artist = Some(value);
                }
            }
            "album_artist_sort" | "albumartistsort" | "albumartistsortorder"
            | "album_artist_sort_order" => {
                if album_artist_sort.is_none() {
                    album_artist_sort = Some(value);
                }
            }
            _ => {}
        }
    }

    album_artist.map(|artist| (artist, album_artist_sort))
}

/// Resize and re-encode cover.jpg with ffmpeg.
/// Falls back if the build does not support "-progressive".
fn process_cover(
    job: &CopyJob,
    ffmpeg: &Path,
    ffprobe: &Path,
    cover_quality: u8,
    debug: bool,
) -> Result<Option<String>> {
    if let Some(parent) = job.dst.parent() {
        fs::create_dir_all(parent)?;
    }

    let src_info = if debug {
        image_info(&job.src, ffprobe)
    } else {
        None
    };

    let src = normalize_ffmpeg_path(&job.src);
    let dst = normalize_ffmpeg_path(&job.dst);
    let output = Command::new(ffmpeg)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-nostats")
        .arg("-y")
        .arg("-i")
        .arg(&src)
        .arg("-vf")
        .arg("scale='min(500,iw)':'min(500,ih)':force_original_aspect_ratio=decrease")
        .arg("-q:v")
        .arg(cover_quality.to_string())
        .arg("-progressive")
        .arg("0")
        .arg("-pix_fmt")
        .arg("yuvj420p")
        .arg(&dst)
        .output()
        .with_context(|| format!("Failed to run ffmpeg for {}", job.src.display()))?;

    let mut output = output;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("Unrecognized option 'progressive'") {
            // Fallback for ffmpeg builds without "-progressive" support.
            output = Command::new(ffmpeg)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .arg("-hide_banner")
                .arg("-loglevel")
                .arg("error")
                .arg("-nostats")
                .arg("-y")
                .arg("-i")
                .arg(&src)
                .arg("-vf")
                .arg("scale='min(500,iw)':'min(500,ih)':force_original_aspect_ratio=decrease")
                .arg("-q:v")
                .arg(cover_quality.to_string())
                .arg("-pix_fmt")
                .arg("yuvj420p")
                .arg(&dst)
                .output()
                .with_context(|| format!("Failed to run ffmpeg for {}", job.src.display()))?;
        }
    }

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.lines().next().unwrap_or("unknown error");
        return Err(anyhow!(
            "ffmpeg exited with status {} ({detail})",
            output.status
        ));
    }

    if debug {
        let dst_info = image_info(&job.dst, ffprobe);
        let src_size = file_size_kb(&job.src);
        let dst_size = file_size_kb(&job.dst);
        let msg = format!(
            "Cover: {} | src {} ({} KB) -> dst {} ({} KB)",
            job.dst.display(),
            fmt_dims(src_info),
            src_size,
            fmt_dims(dst_info),
            dst_size
        );
        Ok(Some(msg))
    } else {
        Ok(None)
    }
}

/// Return image dimensions (width, height) using ffprobe.
fn image_info(path: &Path, ffprobe: &Path) -> Option<(u32, u32)> {
    let path = normalize_ffmpeg_path(path);
    let ffprobe = normalize_ffmpeg_path(ffprobe);
    let output = Command::new(ffprobe)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .arg("-v")
        .arg("error")
        .arg("-select_streams")
        .arg("v:0")
        .arg("-show_entries")
        .arg("stream=width,height")
        .arg("-of")
        .arg("csv=p=0:s=x")
        .arg(path)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    let mut parts = text.split('x');
    let w = parts.next()?.parse::<u32>().ok()?;
    let h = parts.next()?.parse::<u32>().ok()?;
    Some((w, h))
}

/// Format dimensions for debug output.
fn fmt_dims(info: Option<(u32, u32)>) -> String {
    match info {
        Some((w, h)) => format!("{w}x{h}"),
        None => "unknown".to_string(),
    }
}

/// File size in KB (rounded down).
fn file_size_kb(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len() / 1024).unwrap_or(0)
}

/// Settings file path in the current working directory.
fn settings_path() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".music-converter.settings")
}

/// Load settings from disk. Missing file = defaults.
fn load_settings(path: &Path) -> Settings {
    let contents = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return Settings::default(),
    };

    let mut settings = Settings::default();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some(pair) => pair,
            None => continue,
        };
        let value = value.trim();
        match key.trim() {
            "source" => settings.source = if value.is_empty() { None } else { Some(PathBuf::from(value)) },
            "target" => settings.target = if value.is_empty() { None } else { Some(PathBuf::from(value)) },
            "delete" => settings.delete = parse_bool(value),
            "overwrite_covers" => settings.overwrite_covers = parse_bool(value),
            "debug_covers" => settings.debug_covers = parse_bool(value),
            "artist_from_album_artist" => {
                settings.artist_from_album_artist = parse_bool(value)
            }
            "tags_only" => settings.tags_only = parse_bool(value),
            "cover_quality" => settings.cover_quality = value.parse::<u8>().ok(),
            "threads" => settings.threads = value.parse::<usize>().ok(),
            _ => {}
        }
    }
    settings
}

/// Persist settings for the next run.
fn save_settings(path: &Path, config: &Config) -> Result<()> {
    let mut lines = Vec::new();
    lines.push("# music-converter settings".to_string());
    lines.push(format!(
        "source={}",
        config
            .source
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    ));
    lines.push(format!(
        "target={}",
        config
            .target
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    ));
    lines.push(format!("delete={}", config.delete));
    lines.push(format!("overwrite_covers={}", config.overwrite_covers));
    lines.push(format!("debug_covers={}", config.debug_covers));
    lines.push(format!(
        "artist_from_album_artist={}",
        config.artist_from_album_artist
    ));
    lines.push(format!("tags_only={}", config.tags_only));
    lines.push(format!("cover_quality={}", config.cover_quality));
    lines.push(format!("threads={}", config.threads));
    fs::write(path, lines.join("\n"))?;
    Ok(())
}

/// Parse common boolean strings from the settings file.
fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Find ffprobe next to ffmpeg when possible.
fn ffprobe_path(ffmpeg: &Path) -> PathBuf {
    let file = ffmpeg.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if file.eq_ignore_ascii_case("ffmpeg")
        || file.eq_ignore_ascii_case("ffmpeg.exe")
    {
        let mut ffprobe = ffmpeg.to_path_buf();
        ffprobe.set_file_name(if file.to_ascii_lowercase().ends_with(".exe") {
            "ffprobe.exe"
        } else {
            "ffprobe"
        });
        ffprobe
    } else {
        PathBuf::from("ffprobe")
    }
}

/// ffmpeg does not always accept verbatim Windows paths (\\?\...).
/// Convert to a normal path when needed.
fn normalize_ffmpeg_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if let Some(prefix) = path.components().next() {
            if let std::path::Component::Prefix(prefix_component) = prefix {
                match prefix_component.kind() {
                    Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _) => {
                        let text = path.to_string_lossy();
                        if let Some(stripped) = text.strip_prefix(r"\\?\UNC\") {
                            return PathBuf::from(format!(r"\\{}", stripped));
                        }
                        if let Some(stripped) = text.strip_prefix(r"\\?\") {
                            return PathBuf::from(stripped.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    path.to_path_buf()
}

/// Remove empty directories after deletions, but keep source-mirroring dirs.
fn remove_empty_dirs(root: &Path, protected: &HashSet<PathBuf>) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    let mut dirs: Vec<PathBuf> = WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_dir())
        .map(|e| e.path().to_path_buf())
        .collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for dir in dirs {
        if dir == root || protected.contains(&dir) {
            continue;
        }
        if fs::read_dir(&dir).map(|mut i| i.next().is_none()).unwrap_or(false) {
            let _ = fs::remove_dir(&dir);
        }
    }
    Ok(())
}

/// Shared progress state for the TUI.
#[derive(Clone)]
struct ProgressHandle {
    progress: ProgressBar,
    completed: Arc<AtomicUsize>,
    copied: Arc<AtomicUsize>,
    tags_updated: Arc<AtomicUsize>,
    failed: Arc<AtomicUsize>,
    deletions_done: Arc<AtomicUsize>,
    events: Arc<Mutex<VecDeque<String>>>,
}

struct GuiProgress {
    completed: Arc<AtomicUsize>,
    copied: Arc<AtomicUsize>,
    tags_updated: Arc<AtomicUsize>,
    failed: Arc<AtomicUsize>,
    deletions_done: Arc<AtomicUsize>,
    events: Arc<Mutex<VecDeque<String>>>,
    totals: GuiTotals,
}

struct GuiTotals {
    conversions: usize,
    covers: usize,
    tags: usize,
    deletions: usize,
}

impl ProgressHandle {
    /// Push a new line to the "recent activity" list.
    fn push_event(&self, text: String) {
        let mut events = self.events.lock();
        events.push_front(text);
        while events.len() > 8 {
            events.pop_back();
        }
    }
}

fn make_gui_progress(plan: &Plan) -> (ProgressHandle, GuiProgress) {
    let completed = Arc::new(AtomicUsize::new(0));
    let copied = Arc::new(AtomicUsize::new(0));
    let tags_updated = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let deletions_done = Arc::new(AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(VecDeque::new()));

    let handle = ProgressHandle {
        progress: ProgressBar::hidden(),
        completed: completed.clone(),
        copied: copied.clone(),
        tags_updated: tags_updated.clone(),
        failed: failed.clone(),
        deletions_done: deletions_done.clone(),
        events: events.clone(),
    };

    let gui = GuiProgress {
        completed,
        copied,
        tags_updated,
        failed,
        deletions_done,
        events,
        totals: GuiTotals {
            conversions: plan.jobs.len(),
            covers: plan.copy_jobs.len(),
            tags: plan.tag_jobs.len(),
            deletions: plan.deletions.len(),
        },
    };

    (handle, gui)
}

/// Run the TUI flow (interactive setup + progress screen).
fn run_tui(mut config: Config, settings: &Settings) -> Result<()> {
    let mut terminal = setup_terminal()?;
    let mut worker_plan = if config.interactive {
        Plan {
            jobs: Vec::new(),
            copy_jobs: Vec::new(),
            tag_jobs: Vec::new(),
            deletions: Vec::new(),
            source_dirs: HashSet::new(),
        }
    } else {
        match build_plan(&config) {
            Ok(plan) => plan,
            Err(err) => {
                restore_terminal(terminal)?;
                return Err(err);
            }
        }
    };

    if !config.interactive
        && worker_plan.jobs.is_empty()
        && worker_plan.copy_jobs.is_empty()
        && worker_plan.tag_jobs.is_empty()
        && (!config.delete || worker_plan.deletions.is_empty())
    {
        println!("Nothing to do.");
        return Ok(());
    }

    let completed = Arc::new(AtomicUsize::new(0));
    let copied = Arc::new(AtomicUsize::new(0));
    let tags_updated = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let deletions_done = Arc::new(AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(VecDeque::new()));
    let done = Arc::new(AtomicBool::new(false));
    let cancel = Arc::new(AtomicBool::new(false));
    let result = Arc::new(Mutex::new(None));

    let progress = ProgressHandle {
        progress: ProgressBar::hidden(),
        completed: completed.clone(),
        copied: copied.clone(),
        tags_updated: tags_updated.clone(),
        failed: failed.clone(),
        deletions_done: deletions_done.clone(),
        events: events.clone(),
    };

    if config.interactive {
        let proceed = interactive_tui(&mut terminal, &mut config, settings)?;
        if !proceed {
            restore_terminal(terminal)?;
            return Ok(());
        }

        worker_plan = match build_plan(&config) {
            Ok(plan) => plan,
            Err(err) => {
                restore_terminal(terminal)?;
                return Err(err);
            }
        };
        if worker_plan.jobs.is_empty()
            && worker_plan.copy_jobs.is_empty()
            && worker_plan.tag_jobs.is_empty()
            && (!config.delete || worker_plan.deletions.is_empty())
        {
            restore_terminal(terminal)?;
            println!("Nothing to do.");
            return Ok(());
        }
    }

    if config.dry_run {
        restore_terminal(terminal)?;
        print_plan(&worker_plan);
        save_settings(&settings_path(), &config)?;
        return Ok(());
    }

    save_settings(&settings_path(), &config)?;

    if config.delete && !worker_plan.deletions.is_empty() && !config.yes {
        restore_terminal(terminal)?;
        confirm_deletions(&worker_plan.deletions)?;
        terminal = setup_terminal()?;
    }

    let total_copies = worker_plan.copy_jobs.len();
    let total_tags = worker_plan.tag_jobs.len();
    let total_jobs = worker_plan.jobs.len();
    let total_deletions = if config.delete {
        worker_plan.deletions.len()
    } else {
        0
    };

    let worker_done = done.clone();
    let worker_result = result.clone();
    let worker_cancel = cancel.clone();
    let worker_config = config.clone();
    let ui_config = config.clone();
    thread::spawn(move || {
        let res = execute_plan(
            &worker_plan,
            &worker_config,
            Some(progress),
            Some(worker_cancel),
        );
        *worker_result.lock() = Some(res);
        worker_done.store(true, Ordering::Relaxed);
    });

    loop {
        let total = total_jobs;
        let done_count = completed.load(Ordering::Relaxed);
        let copied_count = copied.load(Ordering::Relaxed);
        let tags_count = tags_updated.load(Ordering::Relaxed);
        let failed_count = failed.load(Ordering::Relaxed);
        let del_total = total_deletions;
        let del_done = deletions_done.load(Ordering::Relaxed);

        terminal.draw(|frame| {
            let size = frame.size();
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .margin(1)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Min(5),
                ])
                .split(size);

            let title = Paragraph::new("music-converter")
                .block(Block::default().borders(Borders::ALL).title("Status"));
            frame.render_widget(title, chunks[0]);

            let ratio = if total == 0 {
                1.0
            } else {
                done_count as f64 / total as f64
            };
            let gauge = Gauge::default()
                .block(Block::default().borders(Borders::ALL).title("Conversions"))
                .gauge_style(Style::default().fg(Color::Cyan))
                .ratio(ratio)
                .label(format!("{done_count}/{total} completed, {failed_count} failed"));
            frame.render_widget(gauge, chunks[1]);

            let mut lines = Vec::new();
            lines.push(format!("Deletions: {del_done}/{del_total}"));
            lines.push(format!("Cover copies: {copied_count}/{total_copies}"));
            lines.push(format!("Tag updates: {tags_count}/{total_tags}"));
            lines.push(format!("Threads: {}", ui_config.threads));
            lines.push(String::from("Press Q/Esc to cancel"));
            lines.push(String::from(""));
            lines.push(String::from("Recent activity:"));
            let events_guard = events.lock();
            for item in events_guard.iter() {
                lines.push(item.clone());
            }

            let list = List::new(
                lines
                    .into_iter()
                    .map(ListItem::new)
                    .collect::<Vec<_>>(),
            )
            .block(Block::default().borders(Borders::ALL).title("Details"));
            frame.render_widget(list, chunks[2]);
        })?;

        if crossterm::event::poll(Duration::from_millis(50))? {
            if let crossterm::event::Event::Key(key) = crossterm::event::read()? {
                if key.kind == crossterm::event::KeyEventKind::Press
                    && matches!(
                        key.code,
                        crossterm::event::KeyCode::Char('q')
                            | crossterm::event::KeyCode::Esc
                    )
                {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
        }

        if done.load(Ordering::Relaxed) {
            break;
        }
        thread::sleep(Duration::from_millis(120));
    }

    restore_terminal(terminal)?;

    let final_result = result.lock().take().unwrap_or_else(|| {
        Err(anyhow!("Worker thread did not return a result."))
    });

    match final_result {
        Ok(summary) => {
            println!(
                "Done. Converted: {}, Tags updated: {}, Copied covers: {}, Deleted: {}, Failed: {}",
                summary.converted,
                summary.tags_updated,
                summary.copied,
                summary.deleted,
                summary.failed
            );
            if summary.failed > 0 {
                Err(anyhow!("One or more conversions failed."))
            } else {
                save_settings(&settings_path(), &config)?;
                Ok(())
            }
        }
        Err(err) => Err(err),
    }
}

fn run_gui(mut config: Config, settings: &Settings) -> Result<()> {
    if config.source.is_none() {
        config.source = settings.source.clone();
    }
    if config.target.is_none() {
        config.target = settings.target.clone();
    }

    let app = GuiApp::new(config);
    let options = eframe::NativeOptions::default();
    eframe::run_native(
        "music-converter",
        options,
        Box::new(|_cc| Box::new(app)),
    )
    .map_err(|err| anyhow!("GUI failed: {err}"))?;
    Ok(())
}

struct GuiApp {
    config: Config,
    source_input: String,
    target_input: String,
    status: String,
    last_error: Option<String>,
    running: bool,
    progress: Option<GuiProgress>,
    result: Arc<Mutex<Option<Result<Summary>>>>,
    cancel: Option<Arc<AtomicBool>>,
}

impl GuiApp {
    fn new(config: Config) -> Self {
        let source_input = config
            .source
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let target_input = config
            .target
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        Self {
            config,
            source_input,
            target_input,
            status: "Idle".to_string(),
            last_error: None,
            running: false,
            progress: None,
            result: Arc::new(Mutex::new(None)),
            cancel: None,
        }
    }

    fn sync_config_paths(&mut self) {
        let source = self.source_input.trim();
        self.config.source = if source.is_empty() {
            None
        } else {
            Some(PathBuf::from(source))
        };
        let target = self.target_input.trim();
        self.config.target = if target.is_empty() {
            None
        } else {
            Some(PathBuf::from(target))
        };
    }
}

impl eframe::App for GuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.running {
            if let Some(result) = self.result.lock().take() {
                self.running = false;
                self.cancel = None;
                match result {
                    Ok(summary) => {
                        self.status = format!(
                            "Done. Converted: {}, Tags updated: {}, Covers: {}, Deleted: {}, Failed: {}",
                            summary.converted,
                            summary.tags_updated,
                            summary.copied,
                            summary.deleted,
                            summary.failed
                        );
                        self.last_error = None;
                    }
                    Err(err) => {
                        self.status = "Failed".to_string();
                        self.last_error = Some(err.to_string());
                    }
                }
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("music-converter");
            ui.separator();

            ui.horizontal(|ui| {
                ui.label("Source");
                ui.text_edit_singleline(&mut self.source_input);
                if ui.button("Browse").clicked() {
                    if let Some(path) = FileDialog::new().pick_folder() {
                        self.source_input = path.to_string_lossy().to_string();
                    }
                }
            });
            ui.label(
                egui::RichText::new("FLAC library root (required).")
                    .color(egui::Color32::from_gray(120))
                    .size(12.0),
            );
            ui.horizontal(|ui| {
                ui.label("Target");
                ui.text_edit_singleline(&mut self.target_input);
                if ui.button("Browse").clicked() {
                    if let Some(path) = FileDialog::new().pick_folder() {
                        self.target_input = path.to_string_lossy().to_string();
                    }
                }
            });
            ui.label(
                egui::RichText::new("MP3 library root (required). Must be separate from source.")
                    .color(egui::Color32::from_gray(120))
                    .size(12.0),
            );

            ui.add_space(8.0);
            ui.separator();
            ui.label("Options");
            ui.add_space(4.0);
            ui.group(|ui| {
                ui.checkbox(&mut self.config.delete, "Delete extras");
                ui.label(
                    egui::RichText::new("Remove files in target that are not in source.")
                        .color(egui::Color32::from_gray(120))
                        .size(12.0),
                );
            });
            ui.add_space(4.0);
            ui.group(|ui| {
                ui.checkbox(&mut self.config.overwrite_covers, "Overwrite covers");
                ui.label(
                    egui::RichText::new("Always rewrite cover.jpg even if it already exists.")
                        .color(egui::Color32::from_gray(120))
                        .size(12.0),
                );
            });
            ui.add_space(4.0);
            ui.group(|ui| {
                ui.checkbox(&mut self.config.debug_covers, "Debug covers");
                ui.label(
                    egui::RichText::new("Print cover resize dimensions and sizes.")
                        .color(egui::Color32::from_gray(120))
                        .size(12.0),
                );
            });
            ui.add_space(4.0);
            ui.group(|ui| {
                ui.checkbox(
                    &mut self.config.artist_from_album_artist,
                    "Artist from album artist",
                );
                ui.label(
                    egui::RichText::new("Set MP3 artist tags from FLAC album artist.")
                        .color(egui::Color32::from_gray(120))
                        .size(12.0),
                );
            });
            ui.add_space(4.0);
            ui.group(|ui| {
                ui.checkbox(&mut self.config.tags_only, "Tags-only (no re-encode)");
                ui.label(
                    egui::RichText::new("Update tags without re-encoding existing MP3 files.")
                        .color(egui::Color32::from_gray(120))
                        .size(12.0),
                );
            });
            ui.add_space(4.0);
            ui.group(|ui| {
                ui.checkbox(&mut self.config.dry_run, "Dry run");
                ui.label(
                    egui::RichText::new("Plan only; do not change files.")
                        .color(egui::Color32::from_gray(120))
                        .size(12.0),
                );
            });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!self.running, egui::Button::new("Start"))
                    .clicked()
                {
                    self.sync_config_paths();
                    match require_paths(&self.config) {
                        Ok((source, target)) => {
                            self.config.source = Some(source);
                            self.config.target = Some(target);
                        }
                        Err(err) => {
                            self.last_error = Some(err.to_string());
                            return;
                        }
                    }

                    let plan = match build_plan(&self.config) {
                        Ok(plan) => plan,
                        Err(err) => {
                            self.last_error = Some(err.to_string());
                            return;
                        }
                    };

                    if plan.jobs.is_empty()
                        && plan.copy_jobs.is_empty()
                        && plan.tag_jobs.is_empty()
                        && (!self.config.delete || plan.deletions.is_empty())
                    {
                        self.status = "Nothing to do.".to_string();
                        return;
                    }

                    if self.config.dry_run {
                        self.status = format!(
                            "Planned conversions: {}, covers: {}, tags: {}, deletions: {}",
                            plan.jobs.len(),
                            plan.copy_jobs.len(),
                            plan.tag_jobs.len(),
                            plan.deletions.len()
                        );
                        let _ = save_settings(&settings_path(), &self.config);
                        return;
                    }

                    let (handle, gui_progress) = make_gui_progress(&plan);
                    let cancel = Arc::new(AtomicBool::new(false));
                    let result = self.result.clone();
                    let config = self.config.clone();
                    self.progress = Some(gui_progress);
                    self.cancel = Some(cancel.clone());
                    self.running = true;
                    self.status = "Running...".to_string();
                    self.last_error = None;
                    let _ = save_settings(&settings_path(), &self.config);

                    std::thread::spawn(move || {
                        let res = execute_plan(&plan, &config, Some(handle), Some(cancel));
                        *result.lock() = Some(res);
                    });
                }

                if ui
                    .add_enabled(self.running, egui::Button::new("Cancel"))
                    .clicked()
                {
                    if let Some(cancel) = &self.cancel {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
            });

            if let Some(error) = &self.last_error {
                ui.colored_label(egui::Color32::RED, error);
            }
            ui.label(&self.status);

            if let Some(progress) = &self.progress {
                ui.separator();
                let done = progress.completed.load(Ordering::Relaxed);
                let failed = progress.failed.load(Ordering::Relaxed);
                let copied = progress.copied.load(Ordering::Relaxed);
                let tags = progress.tags_updated.load(Ordering::Relaxed);
                let dels = progress.deletions_done.load(Ordering::Relaxed);
                let total_all = progress.totals.conversions
                    + progress.totals.covers
                    + progress.totals.tags;
                let done_all = done + copied + tags;
                if total_all > 0 {
                    let frac = (done_all as f32) / (total_all as f32);
                    ui.add(egui::ProgressBar::new(frac).show_percentage());
                }

                ui.label(format!(
                    "Conversions: {done}/{total} (failed {failed})",
                    total = progress.totals.conversions
                ));
                ui.label(format!(
                    "Cover copies: {copied}/{total}",
                    total = progress.totals.covers
                ));
                ui.label(format!(
                    "Tag updates: {tags}/{total}",
                    total = progress.totals.tags
                ));
                ui.label(format!(
                    "Deletions: {dels}/{total}",
                    total = progress.totals.deletions
                ));

                let events = progress.events.lock();
                if !events.is_empty() {
                    ui.separator();
                    ui.label("Recent activity:");
                    for line in events.iter() {
                        ui.label(line);
                    }
                }
            }
        });

        ctx.request_repaint_after(Duration::from_millis(120));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let _ = save_settings(&settings_path(), &self.config);
    }
}

/// Configure terminal in raw + alternate screen mode.
fn setup_terminal() -> Result<Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>> {
    use crossterm::{execute, terminal};
    terminal::enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, terminal::EnterAlternateScreen)?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let terminal = Terminal::new(backend)?;
    Ok(terminal)
}

/// Restore terminal state after TUI exits.
fn restore_terminal(
    mut terminal: Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
) -> Result<()> {
    use crossterm::{execute, terminal};
    terminal::disable_raw_mode()?;
    execute!(terminal.backend_mut(), terminal::LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

/// Interactive option picker and path editor.
fn interactive_tui(
    terminal: &mut Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    config: &mut Config,
    settings: &Settings,
) -> Result<bool> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind};

    if config.source.is_none() {
        config.source = settings.source.clone();
    }
    if config.target.is_none() {
        config.target = settings.target.clone();
    }

    #[derive(Clone, Copy)]
    enum EditField {
        Source,
        Target,
    }

    let mut state = ListState::default();
    state.select(Some(0));
    let mut editing: Option<(EditField, String, usize)> = None;
    let mut last_error: Option<String> = None;
    let mut dirty = false;

    loop {
        struct ItemRow {
            label: String,
            description: &'static str,
            toggle: Option<bool>,
        }

        let selected = state.selected().unwrap_or(0);
        let source_display = if let Some((EditField::Source, buffer, cursor)) = &editing {
            format!("Source: \"{}\"", render_edit(buffer, *cursor))
        } else {
            format!("Source: {}", display_path(&config.source))
        };
        let target_display = if let Some((EditField::Target, buffer, cursor)) = &editing {
            format!("Target: \"{}\"", render_edit(buffer, *cursor))
        } else {
            format!("Target: {}", display_path(&config.target))
        };

        let items = vec![
            ItemRow {
                label: source_display,
                description: "FLAC library root (required). Press Enter to edit.",
                toggle: None,
            },
            ItemRow {
                label: target_display,
                description: "MP3 library root (required). Press Enter to edit.",
                toggle: None,
            },
            ItemRow {
                label: "Delete extras: ".to_string(),
                description:
                    "Delete files in the MP3 library that are not expected from the FLAC library.",
                toggle: Some(config.delete),
            },
            ItemRow {
                label: "Overwrite covers: ".to_string(),
                description:
                    "Always rewrite cover.jpg in the MP3 library, even if it already exists.",
                toggle: Some(config.overwrite_covers),
            },
            ItemRow {
                label: "Debug covers: ".to_string(),
                description: "Print cover resize dimensions and file sizes during processing.",
                toggle: Some(config.debug_covers),
            },
            ItemRow {
                label: "Artist from album artist: ".to_string(),
                description:
                    "Set MP3 artist tag from FLAC album artist (also sets artistsort if available).",
                toggle: Some(config.artist_from_album_artist),
            },
            ItemRow {
                label: "Tags-only mode: ".to_string(),
                description:
                    "Update tags without re-encoding existing MP3 files (still converts missing files).",
                toggle: Some(config.tags_only),
            },
        ];

        terminal.draw(|frame| {
            let size = frame.size();
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .margin(1)
                .constraints([Constraint::Length(3), Constraint::Min(5), Constraint::Length(3)])
                .split(size);

            let title = Paragraph::new("Interactive options")
                .block(Block::default().borders(Borders::ALL).title("Setup"));
            frame.render_widget(title, chunks[0]);

            let list_items = items
                .iter()
                .enumerate()
                .map(|(idx, item)| {
                    let title_style = if idx == selected {
                        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    let mut title = vec![Span::styled(item.label.clone(), title_style)];
                    if let Some(enabled) = item.toggle {
                        let (word, color) = if enabled {
                            ("ON", Color::Green)
                        } else {
                            ("OFF", Color::Red)
                        };
                        title.push(Span::styled(word, Style::default().fg(color)));
                    }
                    let mut lines = vec![
                        Line::from(title),
                        Line::from(Span::styled(
                            item.description.to_string(),
                            Style::default().fg(Color::DarkGray),
                        )),
                    ];
                    if idx + 1 != items.len() {
                        lines.push(Line::from(Span::styled(
                            "----------------------------------------",
                            Style::default().fg(Color::DarkGray),
                        )));
                    }
                    ListItem::new(lines)
                })
                .collect::<Vec<_>>();
            let list = List::new(list_items)
                .block(Block::default().borders(Borders::ALL).title("Options"))
                .highlight_style(Style::default())
                .highlight_symbol("  ");
            frame.render_stateful_widget(list, chunks[1], &mut state);

            let help_text = {
                let base =
                    "Up/Down select  Space toggle  Enter edit  S start  Q/Esc quit  (edit: ←/→, Del)";
                if let Some(err) = &last_error {
                    format!("{base}  |  {err}")
                } else {
                    base.to_string()
                }
            };
            let help = Paragraph::new(help_text)
                .block(Block::default().borders(Borders::ALL).title("Help"));
            frame.render_widget(help, chunks[2]);
        })?;

        if event::poll(Duration::from_millis(200))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                    if let Some((field, buffer, cursor)) = &mut editing {
                        let mut chars: Vec<char> = buffer.chars().collect();
                        match key.code {
                            KeyCode::Enter => {
                                let text = buffer.trim();
                                let value = if text.is_empty() {
                                    None
                                } else {
                                    Some(PathBuf::from(text))
                                };
                            match field {
                                EditField::Source => {
                                    if config.source != value {
                                        dirty = true;
                                    }
                                    config.source = value;
                                }
                                EditField::Target => {
                                    if config.target != value {
                                        dirty = true;
                                    }
                                    config.target = value;
                                }
                            }
                                editing = None;
                            }
                            KeyCode::Esc => {
                                editing = None;
                            }
                            KeyCode::Backspace => {
                                if *cursor > 0 && *cursor <= chars.len() {
                                    chars.remove(*cursor - 1);
                                    *cursor -= 1;
                                    *buffer = chars.iter().collect();
                                }
                            }
                            KeyCode::Delete => {
                                if *cursor < chars.len() {
                                    chars.remove(*cursor);
                                    *buffer = chars.iter().collect();
                                }
                            }
                            KeyCode::Left => {
                                if *cursor > 0 {
                                    *cursor -= 1;
                                }
                            }
                            KeyCode::Right => {
                                if *cursor < chars.len() {
                                    *cursor += 1;
                                }
                            }
                            KeyCode::Home => {
                                *cursor = 0;
                            }
                            KeyCode::End => {
                                *cursor = chars.len();
                            }
                            KeyCode::Char(ch) => {
                                if *cursor <= chars.len() {
                                    chars.insert(*cursor, ch);
                                    *cursor += 1;
                                    *buffer = chars.iter().collect();
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }

                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => {
                        if dirty {
                            let _ = save_settings(&settings_path(), config);
                        }
                        return Ok(false);
                    }
                    KeyCode::Char('s') | KeyCode::Char('S') => {
                        match (config.source.as_ref(), config.target.as_ref()) {
                            (Some(source), Some(target)) => match validate_paths(source, target) {
                                Ok((source, target)) => {
                                    config.source = Some(source);
                                    config.target = Some(target);
                                    last_error = None;
                                    if dirty {
                                        let _ = save_settings(&settings_path(), config);
                                    }
                                    return Ok(true);
                                }
                                Err(err) => {
                                    last_error = Some(err.to_string());
                                }
                            },
                            _ => {
                                last_error =
                                    Some("Source and target are required.".to_string());
                            }
                        }
                    }
                    KeyCode::Up => {
                        let idx = state.selected().unwrap_or(0);
                        let next = if idx == 0 { items.len() - 1 } else { idx - 1 };
                        state.select(Some(next));
                    }
                    KeyCode::Down => {
                        let idx = state.selected().unwrap_or(0);
                        let next = if idx + 1 >= items.len() { 0 } else { idx + 1 };
                        state.select(Some(next));
                    }
                    KeyCode::Enter => match state.selected().unwrap_or(0) {
                        0 => {
                            let buffer = config
                                .source
                                .as_ref()
                                .map(|p| p.to_string_lossy().to_string())
                                .unwrap_or_default();
                            let cursor = buffer.chars().count();
                            editing = Some((
                                EditField::Source,
                                buffer,
                                cursor,
                            ));
                        }
                        1 => {
                            let buffer = config
                                .target
                                .as_ref()
                                .map(|p| p.to_string_lossy().to_string())
                                .unwrap_or_default();
                            let cursor = buffer.chars().count();
                            editing = Some((
                                EditField::Target,
                                buffer,
                                cursor,
                            ));
                        }
                        _ => {}
                    },
                    KeyCode::Char(' ') => match state.selected().unwrap_or(0) {
                        2 => {
                            config.delete = !config.delete;
                            dirty = true;
                        }
                        3 => {
                            config.overwrite_covers = !config.overwrite_covers;
                            dirty = true;
                        }
                        4 => {
                            config.debug_covers = !config.debug_covers;
                            dirty = true;
                        }
                        5 => {
                            config.artist_from_album_artist = !config.artist_from_album_artist;
                            dirty = true;
                        }
                        6 => {
                            config.tags_only = !config.tags_only;
                            dirty = true;
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
    }
}

/// Convenience for ON/OFF labels.
fn on_off(value: bool) -> &'static str {
    if value {
        "ON"
    } else {
        "OFF"
    }
}

/// Display a path in quotes, or "<unset>" if missing.
fn display_path(path: &Option<PathBuf>) -> String {
    let inner = path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "<unset>".to_string());
    format!("\"{inner}\"")
}

/// Render inline editor buffer with a visible cursor marker.
fn render_edit(buffer: &str, cursor: usize) -> String {
    let mut chars: Vec<char> = buffer.chars().collect();
    let cursor = cursor.min(chars.len());
    chars.insert(cursor, '¦');
    chars.iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp_dir(name: &str) -> PathBuf {
        let mut base = std::env::temp_dir();
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        base.push(format!("music-converter-test-{name}-{stamp}"));
        fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn is_subpath_respects_boundaries() {
        let sep = std::path::MAIN_SEPARATOR;
        let parent = format!("{sep}a{sep}b");
        let child = format!("{sep}a{sep}b{sep}c");
        let not_child = format!("{sep}a{sep}bc");
        assert!(is_subpath(&parent, &child));
        assert!(!is_subpath(&parent, &not_child));
    }

    #[test]
    fn normalize_path_for_compare_trims_separators() {
        #[cfg(windows)]
        let path = PathBuf::from(r"C:\Music\\");
        #[cfg(not(windows))]
        let path = PathBuf::from("/tmp//music/");
        let normalized = normalize_path_for_compare(&path);
        assert!(!normalized.ends_with(std::path::MAIN_SEPARATOR));
    }

    #[test]
    fn validate_paths_rejects_nested() {
        let root = temp_dir("validate");
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        assert!(validate_paths(&source, &target).is_ok());
        let nested = source.join("nested");
        fs::create_dir_all(&nested).unwrap();
        assert!(validate_paths(&source, &nested).is_err());
        assert!(validate_paths(&nested, &target).is_ok());
        let nested_target = target.join("inner");
        fs::create_dir_all(&nested_target).unwrap();
        assert!(validate_paths(&nested_target, &target).is_err());
    }

    #[test]
    fn tags_only_creates_tag_jobs() {
        let root = temp_dir("tags-only");
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        let rel = PathBuf::from("Artist/Album/track.flac");
        let source_file = source.join(&rel);
        fs::create_dir_all(source_file.parent().unwrap()).unwrap();

        let target_file = target.join(rel.with_extension("mp3"));
        fs::create_dir_all(target_file.parent().unwrap()).unwrap();
        fs::write(&target_file, b"mp3").unwrap();

        // Ensure source mtime is newer than target.
        std::thread::sleep(Duration::from_millis(10));
        fs::write(&source_file, b"flac").unwrap();

        let config = Config {
            source: Some(source),
            target: Some(target),
            tui: false,
            dry_run: false,
            delete: false,
            yes: false,
            threads: 1,
            ffmpeg: PathBuf::from("ffmpeg"),
            overwrite_covers: false,
            cover_quality: 4,
            debug_covers: false,
            artist_from_album_artist: true,
            tags_only: true,
            interactive: false,
        };

        let plan = build_plan(&config).unwrap();
        assert_eq!(plan.jobs.len(), 0);
        assert_eq!(plan.tag_jobs.len(), 1);
    }

    #[test]
    fn tags_only_missing_mp3_still_converts() {
        let root = temp_dir("tags-only-missing");
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        let rel = PathBuf::from("Artist/Album/track.flac");
        let source_file = source.join(&rel);
        fs::create_dir_all(source_file.parent().unwrap()).unwrap();
        fs::write(&source_file, b"flac").unwrap();

        let config = Config {
            source: Some(source),
            target: Some(target),
            tui: false,
            dry_run: false,
            delete: false,
            yes: false,
            threads: 1,
            ffmpeg: PathBuf::from("ffmpeg"),
            overwrite_covers: false,
            cover_quality: 4,
            debug_covers: false,
            artist_from_album_artist: true,
            tags_only: true,
            interactive: false,
        };

        let plan = build_plan(&config).unwrap();
        assert_eq!(plan.jobs.len(), 1);
        assert_eq!(plan.tag_jobs.len(), 0);
    }

    #[test]
    fn build_plan_detects_cover_and_deletions() {
        let root = temp_dir("plan-cover-delete");
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        let cover_rel = PathBuf::from("Artist/Album/cover.jpg");
        let cover_src = source.join(&cover_rel);
        fs::create_dir_all(cover_src.parent().unwrap()).unwrap();
        fs::write(&cover_src, b"jpg").unwrap();

        let extra = target.join("extra.txt");
        fs::write(&extra, b"extra").unwrap();

        let config = Config {
            source: Some(source),
            target: Some(target),
            tui: false,
            dry_run: false,
            delete: true,
            yes: false,
            threads: 1,
            ffmpeg: PathBuf::from("ffmpeg"),
            overwrite_covers: false,
            cover_quality: 4,
            debug_covers: false,
            artist_from_album_artist: false,
            tags_only: false,
            interactive: false,
        };

        let plan = build_plan(&config).unwrap();
        assert_eq!(plan.copy_jobs.len(), 1);
        assert_eq!(plan.deletions.len(), 1);
    }

    #[test]
    fn load_save_settings_roundtrip() {
        let root = temp_dir("settings");
        let path = root.join("settings.txt");
        let config = Config {
            source: Some(PathBuf::from("C:\\Music\\FLAC")),
            target: Some(PathBuf::from("C:\\Music\\MP3")),
            tui: false,
            dry_run: false,
            delete: true,
            yes: false,
            threads: 3,
            ffmpeg: PathBuf::from("ffmpeg"),
            overwrite_covers: true,
            cover_quality: 6,
            debug_covers: true,
            artist_from_album_artist: true,
            tags_only: true,
            interactive: false,
        };

        save_settings(&path, &config).unwrap();
        let loaded = load_settings(&path);
        assert_eq!(loaded.source, config.source);
        assert_eq!(loaded.target, config.target);
        assert_eq!(loaded.delete, Some(true));
        assert_eq!(loaded.overwrite_covers, Some(true));
        assert_eq!(loaded.debug_covers, Some(true));
        assert_eq!(loaded.artist_from_album_artist, Some(true));
        assert_eq!(loaded.tags_only, Some(true));
        assert_eq!(loaded.cover_quality, Some(6));
        assert_eq!(loaded.threads, Some(3));
    }

    #[test]
    fn parse_bool_accepts_common_values() {
        assert_eq!(parse_bool("true"), Some(true));
        assert_eq!(parse_bool("1"), Some(true));
        assert_eq!(parse_bool("yes"), Some(true));
        assert_eq!(parse_bool("on"), Some(true));
        assert_eq!(parse_bool("false"), Some(false));
        assert_eq!(parse_bool("0"), Some(false));
        assert_eq!(parse_bool("no"), Some(false));
        assert_eq!(parse_bool("off"), Some(false));
        assert_eq!(parse_bool("maybe"), None);
    }

    #[test]
    fn render_edit_inserts_cursor() {
        assert_eq!(render_edit("abc", 0), "¦abc");
        assert_eq!(render_edit("abc", 1), "a¦bc");
        assert_eq!(render_edit("abc", 3), "abc¦");
    }

    #[test]
    fn display_path_wraps_quotes() {
        let path = Some(PathBuf::from("C:\\Music"));
        assert_eq!(display_path(&path), "\"C:\\Music\"");
        assert_eq!(display_path(&None), "\"<unset>\"");
    }
}
