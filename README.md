# music-converter

This project was written using OpenAI's Codex.

CLI/TUI tool to keep an MP3 mirror of a FLAC library using ffmpeg. It converts only new or modified FLAC files and can delete extra files/folders from the target so it stays in sync.

## Requirements

- Rust toolchain (edition 2021)
- `ffmpeg` available on PATH (or provide `--ffmpeg`)

## Usage

```bash
cargo run -- --source "D:\Music\FLAC" --target "D:\Music\MP3"
```

No-args mode (opens TUI with interactive options):

```bash
cargo run --
```

TUI mode:

```bash
cargo run -- --source "D:\Music\FLAC" --target "D:\Music\MP3" --tui
```

Dry run (plan only):

```bash
cargo run -- --source "D:\Music\FLAC" --target "D:\Music\MP3" --dry-run
```

## Behavior

- Converts `.flac` to `.mp3` using `ffmpeg` with V0 VBR.
- Only re-converts when the source file is newer than the target.
- Copies `cover.jpg` files and updates them when the source is newer.
- Cover re-encode attempts non-progressive JPEGs; if ffmpeg doesn’t support the `-progressive` option, it falls back automatically.
- By default, deletes files in the target that are not expected from the source. You will be prompted before deletion unless `--yes` is provided.
- Non-FLAC files in the source are not copied.
- The target must be a separate folder (not the same as source and not nested inside it).

## Common options

```
--tui            Enable TUI mode
--dry-run        Show planned actions without changes
--delete false   Disable deletion in target
--yes            Skip confirmation prompts
--threads N      Parallel conversions (default: available cores)
--ffmpeg PATH    Use a specific ffmpeg binary
--overwrite-covers  Always rewrite cover.jpg in target
--cover-quality N   JPEG quality for covers (2=high, 31=low, default 4)
--debug-covers      Print cover resize debug info
--artist-from-album-artist  Set MP3 artist tag from FLAC album artist (also sets artistsort if available)
--interactive       Show interactive TUI option selector before running
--no-interactive    Skip interactive TUI option selector

TUI controls
- Interactive screen: Up/Down select, Space toggle, Enter edit source/target, S start, Q/Esc quit
- During sync: Q/Esc requests cancel

Notes
- When using `--tui`, the interactive screen shows by default. Use `--no-interactive` to skip it.
- When no arguments are provided, the app starts the TUI with the interactive screen by default.
- Last chosen options are saved to `.music-converter.settings` in the current directory and loaded on the next run.
```
