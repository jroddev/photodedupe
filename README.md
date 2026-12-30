# photodedupe

Find and safely collapse duplicate photos (and later videos) across directory trees where
file names, timestamps and metadata differ.

Two flows:

- **Flow A — `review <dir...>`** (P1): scan a tree, group duplicate photos, show each group in a
  local browser UI with paths and a suggested keep, let you pick what stays; the rest is moved
  to a dedupe directory.
- **Flow B — `match --organized <dir> --backlog <dir>`**: find photos in the backlog tree that
  already exist in the organised tree. Exact copies are moved (with `--apply`); perceptual
  matches are listed for review (`--ui` arrives in P1).

"Remove" always means move to a dedupe directory. Nothing is ever deleted.

## Status: P0 (CLI scanner, cache, grouping, Flow B match, safe mover, undo)

No web UI, no video indexing, no HEIC, no RAW decoding yet.

### Build & test

```sh
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
```

The binary is `target/release/photodedupe`. Edition 2024, Rust 1.92.

### Cache

SQLite cache lives at `~/.cache/photodedupe/photodedupe.db` (WAL mode, batched commits).
Override with `--cache-dir <DIR>` (global flag) or `PHOTODEDUPE_CACHE_DIR`. The cache is
incremental: a file is a hit when its path, size and mtime (±2 s) match, so rescanning an
unchanged tree performs zero decodes. Identical sha256 content reuses the existing perceptual
fingerprint without decoding.

### Commands

#### `scan` — index trees and print a pre-flight summary

```sh
photodedupe scan ~/Pictures ~/Downloads
photodedupe scan ~/Pictures --workers 4 --cache-dir /tmp/pd-cache
```

Prints files seen, indexed/unique images, exact groups, near groups, reclaimable bytes,
cache hits/decodes, skipped counts by reason (`corrupt`, `raw`, `video`, `empty`,
`unsupported`, `read_error`), and a warning if the dedupe root is on a different filesystem
(`st_dev`) than a source. Per-file errors (corrupt JPEG, unreadable file) are recorded as
skipped and never abort the scan.

Skipped during walks: hidden files/dirs (`.*`), `@eaDir`, `#recycle`, `@Recycle`, `.@__thumb`,
`lost+found`, zero-byte files, any `_photodedupe` directory, and the dedupe root.
RAW (`.cr2 .nef .arw .dng`) and video (`.mp4 .mov .m4v .3gp .avi`) are counted and reported
as skipped, not indexed. Symlinks are not followed.

#### `match` — Flow B (dry-run by default)

```sh
photodedupe match --organized ~/Photos/Organised --backlog ~/Photos/Backlog
photodedupe match --organized ~/Photos/Organised --backlog ~/Photos/Backlog --apply
photodedupe match --organized A --backlog B --apply --out /mnt/nas/dedupe
```

- Refuses to run if the two trees overlap (canonical path check).
- Exact matches: identical sha256. Only these are moved, and only with `--apply`.
- Near matches: perceptual candidates found with exact multi-index hashing (8 × 8-bit pHash
  bands), verified by aspect ratio (within 10%), pHash Hamming distance (<= 10) and RGB MAD on
  the 16×16 thumbnail (looser for Hamming <= 4, stricter for 5..=10). They are reported as
  **review needed (P1 UI)** and are never moved.
- Report shows, per match: organised file, backlog file(s), kind (`exact`/`near`), confidence
  (hamming + MAD), keep suggestion with a lexicographic reason (organised tree → earliest
  date → larger pixel count → larger size → cleaner path) and reclaimable bytes.
- Dedupe root default: `<backlog>/_photodedupe/dedupe` (or `--out`).
- `--apply` moves exact matches to `<dedupe-root>/<backlog-relative-path>` and writes
  `<dedupe-root>/_photodedupe/runs/<run-id>/moves.jsonl` (fsynced per line) plus
  `summary.txt`. Collisions get a suffix before the extension (`IMG_001__dup1.jpg`, checked
  case-insensitively).

#### `undo` — restore moves from a manifest

```sh
photodedupe undo <dedupe-root>/_photodedupe/runs/<run-id>/moves.jsonl
```

Replays moves in reverse order, verifies the moved file's sha256/size, refuses to overwrite
an existing file at the original path, and appends undo events so a second `undo` is a no-op.
Same-filesystem moves use `rename`; cross-filesystem moves copy to `<dst>/.tmp.<uuid>`, fsync,
verify sha256, copy permissions/mtime, atomically rename, then unlink the source.

### Perceptual fingerprints

- **Exact**: `sha256` of raw bytes (file read once into memory).
- **pHash**: EXIF-rotated grayscale 32×32 → 8×8 low-frequency DCT-II coefficients via a fixed
  8×32 basis matrix → bit = coefficient > median of the 64 coefficients.
- **rgb16**: 16×16 RGB thumbnail, 768-byte BLOB, used for colour gating and MAD checks from
  cache without re-reading source files.

Gating thresholds and group cap live in one constants block in `src/model.rs`.
