# music-converter

This project was written using OpenAI's Codex.

CLI/TUI tool to keep an MP3 mirror of a FLAC library using ffmpeg. It converts only new or modified FLAC files and can delete extra files/folders from the target so it stays in sync.

## Quick Start

```bash
cargo run --
```

## Requirements

- Rust toolchain (edition 2021)
- `ffmpeg` available on PATH (or provide `--ffmpeg`)

## Usage

```bash
cargo run -- --source "D:\Music\FLAC" --target "D:\Music\MP3"
```

No-args mode (opens GUI):

```bash
cargo run --
```

TUI mode:

```bash
cargo run -- --source "D:\Music\FLAC" --target "D:\Music\MP3" --tui
```

GUI mode:

```bash
cargo run -- --source "D:\Music\FLAC" --target "D:\Music\MP3" --gui
```

The GUI includes folder pickers and a live progress bar.

## Screenshot

![GUI screenshot](assets/gui.png)

Dry run (plan only):

```bash
cargo run -- --source "D:\Music\FLAC" --target "D:\Music\MP3" --dry-run
```

## How It Works

Builds a sync plan, converts missing/stale MP3s, copies covers, and deletes extra files in the target.

## Behavior

- Converts `.flac` to `.mp3` using `ffmpeg` with V0 VBR.
- Only re-converts when the source file is newer than the target.
- Copies `cover.jpg` files and updates them when the source is newer.
- Cover re-encode attempts non-progressive JPEGs; if ffmpeg doesn’t support the `-progressive` option, it falls back automatically.
- By default, deletes files in the target that are not expected from the source. You will be prompted before deletion unless `--yes` is provided.
- Non-FLAC files in the source are not copied.
- The target must be a separate folder (not the same as source and not nested inside it).

## Configuration

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--source` | path | none | FLAC library root (required). |
| `--target` | path | none | MP3 library root (required). |
| `--tui` | bool | false | Use the TUI. |
| `--gui` | bool | false | Use the desktop GUI. |
| `--interactive` | bool | false | Show interactive selector before running. |
| `--no-interactive` | bool | false | Skip interactive selector. |
| `--dry-run` | bool | false | Plan only; do not change files. |
| `--delete` | bool | true | Delete extra files in target. |
| `--yes` | bool | false | Skip delete confirmation. |
| `--threads` | number | cores | Parallel conversion threads. |
| `--ffmpeg` | path | `ffmpeg` | ffmpeg binary path. |
| `--overwrite-covers` | bool | false | Always rewrite `cover.jpg`. |
| `--cover-quality` | number | 4 | JPEG quality (2=high, 31=low). |
| `--debug-covers` | bool | false | Print cover resize info. |
| `--artist-from-album-artist` | bool | false | Set MP3 `artist` from FLAC `album_artist`. |
| `--tags-only` | bool | false | Update tags without re-encoding existing MP3 files. |

## Common options

```
--tui            Enable TUI mode
--gui            Enable GUI mode
--dry-run        Show planned actions without changes
--delete false   Disable deletion in target
--yes            Skip confirmation prompts
--threads N      Parallel conversions (default: available cores)
--ffmpeg PATH    Use a specific ffmpeg binary
--overwrite-covers  Always rewrite cover.jpg in target
--cover-quality N   JPEG quality for covers (2=high, 31=low, default 4)
--debug-covers      Print cover resize debug info
--artist-from-album-artist  Set MP3 artist tag from FLAC album artist (also sets artistsort if available)
--tags-only         Update tags without re-encoding existing MP3 files
--interactive       Show interactive TUI option selector before running
--no-interactive    Skip interactive TUI option selector

TUI controls
- Interactive screen: Up/Down select, Space toggle, Enter edit source/target, S start, Q/Esc quit
- During sync: Q/Esc requests cancel

Notes
- When using `--tui`, the interactive screen shows by default. Use `--no-interactive` to skip it.
- When no arguments are provided, the app starts the GUI by default.
- Last chosen options are saved to `.music-converter.settings` in the current directory and loaded on the next run.
```

## Settings File

The app stores the last selected options in `.music-converter.settings` in the current working directory.

## Contributing

PRs are welcome. Keep changes small and focused when possible.

## License

MIT
