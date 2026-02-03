use anyhow::{anyhow, Context, Result};
use clap::Parser;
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
    /// Show interactive TUI option selector before running.
    #[arg(long, default_value_t = false)]
    interactive: bool,
    /// Skip interactive TUI option selector.
    #[arg(long, default_value_t = false)]
    no_interactive: bool,
}

#[derive(Clone, Debug)]
struct Job {
    src: PathBuf,
    dst: PathBuf,
}

#[derive(Clone, Debug)]
struct CopyJob {
    src: PathBuf,
    dst: PathBuf,
}

#[derive(Debug)]
struct Plan {
    jobs: Vec<Job>,
    copy_jobs: Vec<CopyJob>,
    deletions: Vec<PathBuf>,
    source_dirs: HashSet<PathBuf>,
}

#[derive(Default, Debug)]
struct Summary {
    converted: usize,
    copied: usize,
    failed: usize,
    deleted: usize,
}

#[derive(Default, Debug)]
struct Settings {
    source: Option<PathBuf>,
    target: Option<PathBuf>,
    delete: Option<bool>,
    overwrite_covers: Option<bool>,
    debug_covers: Option<bool>,
    artist_from_album_artist: Option<bool>,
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
    } else {
        run_cli(config)?;
    }

    Ok(())
}

#[derive(Clone, Debug)]
struct Config {
    source: Option<PathBuf>,
    target: Option<PathBuf>,
    tui: bool,
    dry_run: bool,
    delete: bool,
    yes: bool,
    threads: usize,
    ffmpeg: PathBuf,
    overwrite_covers: bool,
    cover_quality: u8,
    debug_covers: bool,
    artist_from_album_artist: bool,
    interactive: bool,
}

fn normalize_args(args: Args, no_args: bool, settings: &Settings) -> Result<Config> {
    if no_args {
        return Ok(Config {
            source: settings.source.clone(),
            target: settings.target.clone(),
            tui: true,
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
            interactive: if args.no_interactive {
                false
            } else {
                true
            },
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
        dry_run: args.dry_run,
        delete: args.delete,
        yes: args.yes,
        threads: args.threads.max(1),
        ffmpeg: args.ffmpeg,
        overwrite_covers: args.overwrite_covers,
        cover_quality: args.cover_quality.clamp(2, 31),
        debug_covers: args.debug_covers,
        artist_from_album_artist: args.artist_from_album_artist,
        interactive: if args.no_interactive {
            false
        } else if args.interactive {
            true
        } else {
            args.tui
        },
    })
}

fn canonicalize_existing(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).map_err(|err| anyhow!("{err}"))
}

fn to_abs(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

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

fn validate_paths(source: &Path, target: &Path) -> Result<(PathBuf, PathBuf)> {
    let source = canonicalize_existing(source)
        .with_context(|| format!("Source path not found: {}", source.display()))?;
    let target_abs = to_abs(target)?;
    let source_norm = normalize_path(&source);
    let target_norm = normalize_path(&target_abs);

    if source_norm == target_norm {
        return Err(anyhow!("Target must be a separate folder (different from source)."));
    }
    if target_norm.starts_with(&source_norm) {
        return Err(anyhow!("Target must not be inside the source folder."));
    }
    if source_norm.starts_with(&target_norm) {
        return Err(anyhow!("Source must not be inside the target folder."));
    }
    Ok((source, target_abs))
}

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

fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

fn is_flac(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("flac"))
        .unwrap_or(false)
}

fn is_cover(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.eq_ignore_ascii_case("cover.jpg"))
        .unwrap_or(false)
}

fn build_plan(config: &Config) -> Result<Plan> {
    let (source, target) = require_paths(config)?;

    let mut jobs = Vec::new();
    let mut copy_jobs = Vec::new();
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
            jobs.push(Job {
                src: path.to_path_buf(),
                dst: target_path,
            });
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
        deletions,
        source_dirs,
    })
}

fn print_plan(plan: &Plan) {
    println!("Planned conversions: {}", plan.jobs.len());
    println!("Planned cover copies: {}", plan.copy_jobs.len());
    println!("Planned deletions: {}", plan.deletions.len());
}

fn run_cli(config: Config) -> Result<()> {
    let plan = build_plan(&config)?;
    if config.dry_run {
        print_plan(&plan);
        save_settings(&settings_path(), &config)?;
        return Ok(());
    }

    if plan.jobs.is_empty()
        && plan.copy_jobs.is_empty()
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
        "Done. Converted: {}, Copied covers: {}, Deleted: {}, Failed: {}",
        summary.converted, summary.copied, summary.deleted, summary.failed
    );

    if summary.failed > 0 {
        return Err(anyhow!("One or more conversions failed."));
    }

    save_settings(&settings_path(), &config)?;
    Ok(())
}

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

    if plan.copy_jobs.is_empty() && plan.jobs.is_empty() {
        return Ok(summary);
    }

    let errors = Arc::new(Mutex::new(Vec::new()));
    let conv_ok = Arc::new(AtomicUsize::new(0));
    let copy_ok = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));

    let total_tasks = plan.jobs.len() + plan.copy_jobs.len();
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
    let ffprobe = ffprobe_path(&ffmpeg);
    let cover_quality = config.cover_quality;
    let debug_covers = config.debug_covers;
    let cancel = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    pool.install(|| {
        let conv_ok = conv_ok.clone();
        let copy_ok = copy_ok.clone();
        let failed = failed.clone();
        let cancel_copy = cancel.clone();
        let cancel_conv = cancel.clone();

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
    });

    bar.finish_and_clear();

    let errors = errors.lock();
    summary.failed = failed.load(Ordering::Relaxed);
    summary.converted = conv_ok.load(Ordering::Relaxed);
    summary.copied = copy_ok.load(Ordering::Relaxed);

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

fn fmt_dims(info: Option<(u32, u32)>) -> String {
    match info {
        Some((w, h)) => format!("{w}x{h}"),
        None => "unknown".to_string(),
    }
}

fn file_size_kb(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len() / 1024).unwrap_or(0)
}

fn settings_path() -> PathBuf {
    std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".music-converter.settings")
}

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
            "cover_quality" => settings.cover_quality = value.parse::<u8>().ok(),
            "threads" => settings.threads = value.parse::<usize>().ok(),
            _ => {}
        }
    }
    settings
}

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
    lines.push(format!("cover_quality={}", config.cover_quality));
    lines.push(format!("threads={}", config.threads));
    fs::write(path, lines.join("\n"))?;
    Ok(())
}

fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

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

#[derive(Clone)]
struct ProgressHandle {
    progress: ProgressBar,
    completed: Arc<AtomicUsize>,
    copied: Arc<AtomicUsize>,
    failed: Arc<AtomicUsize>,
    deletions_done: Arc<AtomicUsize>,
    events: Arc<Mutex<VecDeque<String>>>,
}

impl ProgressHandle {
    fn push_event(&self, text: String) {
        let mut events = self.events.lock();
        events.push_front(text);
        while events.len() > 8 {
            events.pop_back();
        }
    }
}

fn run_tui(mut config: Config, settings: &Settings) -> Result<()> {
    let mut terminal = setup_terminal()?;
    let mut worker_plan = if config.interactive {
        Plan {
            jobs: Vec::new(),
            copy_jobs: Vec::new(),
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
        && (!config.delete || worker_plan.deletions.is_empty())
    {
        println!("Nothing to do.");
        return Ok(());
    }

    let completed = Arc::new(AtomicUsize::new(0));
    let copied = Arc::new(AtomicUsize::new(0));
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
                "Done. Converted: {}, Copied covers: {}, Deleted: {}, Failed: {}",
                summary.converted, summary.copied, summary.deleted, summary.failed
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

fn setup_terminal() -> Result<Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>> {
    use crossterm::{execute, terminal};
    terminal::enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, terminal::EnterAlternateScreen)?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let terminal = Terminal::new(backend)?;
    Ok(terminal)
}

fn restore_terminal(
    mut terminal: Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
) -> Result<()> {
    use crossterm::{execute, terminal};
    terminal::disable_raw_mode()?;
    execute!(terminal.backend_mut(), terminal::LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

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
                                EditField::Source => config.source = value,
                                EditField::Target => config.target = value,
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
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(false),
                    KeyCode::Char('s') | KeyCode::Char('S') => {
                        match (config.source.as_ref(), config.target.as_ref()) {
                            (Some(source), Some(target)) => match validate_paths(source, target) {
                                Ok((source, target)) => {
                                    config.source = Some(source);
                                    config.target = Some(target);
                                    last_error = None;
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
                        2 => config.delete = !config.delete,
                        3 => config.overwrite_covers = !config.overwrite_covers,
                        4 => config.debug_covers = !config.debug_covers,
                        5 => config.artist_from_album_artist = !config.artist_from_album_artist,
                        _ => {}
                    },
                    _ => {}
                }
            }
        }
    }
}

fn on_off(value: bool) -> &'static str {
    if value {
        "ON"
    } else {
        "OFF"
    }
}

fn display_path(path: &Option<PathBuf>) -> String {
    let inner = path
        .as_ref()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "<unset>".to_string());
    format!("\"{inner}\"")
}

fn render_edit(buffer: &str, cursor: usize) -> String {
    let mut chars: Vec<char> = buffer.chars().collect();
    let cursor = cursor.min(chars.len());
    chars.insert(cursor, '¦');
    chars.iter().collect()
}
