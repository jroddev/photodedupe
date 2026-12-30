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

## Status: P1 (P0 CLI + local review web UI for Flow A and Flow B near matches)

No video indexing, no HEIC, no RAW decoding yet.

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

Local UI artifacts also live under the cache dir:

- `~/.cache/photodedupe/thumbs/<sha256>.jpg` — 512px JPEG thumbnails (quality 80), generated on
  first request and reused.
- `~/.cache/photodedupe/reviews/<session-id>.json` — persisted review session (groups, record
  ids, resolved/skipped state, undo stack). The session id is derived from the flow, roots and
  dedupe root, so restarting `review` / `match --ui` on the same trees resumes the same review.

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

#### `review` — Flow A (scan, group, review in a local web UI)

```sh
photodedupe review ~/Pictures
photodedupe review ~/Pictures ~/Downloads --out /mnt/nas/dedupe --port 8765 --no-open
photodedupe review ~/Pictures --workers 2
```

- Scans incrementally (reusing the cache), groups exact + near duplicates, prints the P0
  pre-flight summary (including the dedupe root in use and an example destination), then serves
  a single-page review UI on `127.0.0.1:<port>` (default port 0 = ephemeral; the actual port is
  printed).
- Prints `http://127.0.0.1:<port>/?token=<token>` and opens it with `xdg-open` unless
  `--no-open` (an `xdg-open` failure is ignored; the URL is still printed).
- Per-run random 32-hex token: required as `?token=` on the page, and as `X-PD-Token` header
  (or JSON `token` field / query param) on API calls. Missing/wrong token → 403.
- Exact tab: cards with standard multi-select keep checkboxes (the suggested keep is
  pre-checked; unchecking the last keep is reverted with a toast), plus a confirmed **Bulk
  apply exact suggestions** button with an in-page modal. Near tab: same cards plus a
  suggested-keep badge/reason, role labels for Flow B (`ORGANISED`/`BACKLOG`) and `.MOV`/`.AAE`
  companion warnings. Each card has a plan strip (`Keep: … · Move N files (size) → relative
  destinations`), each non-kept record shows its destination relative to the dedupe root, the
  Confirm button shows the move count/size, and the top chrome shows the dedupe folder. Filter
  by All/Open/Resolved/Skipped; click a thumbnail (hover/focus shows a Zoom pill) for the
  lightbox (full-res image or `<video>` for video mime types; `/file/<id>` supports HTTP Range)
  with a Keep-this-photo toggle. Resolved cards show KEPT/MOVED pills plus the manifest and
  copyable shell-quoted `photodedupe undo '<manifest>'` command, and confirm auto-advances to
  the next open group.
- Keyboard: `1`–`9` make record n the only keep, Shift+`1`–`9` toggle record n in/out (never
  below one keep), `Enter` confirm active group, `s` skip, `z` undo, `j`/`k` or `↓`/`↑`
  next/prev group, `?` shortcuts; in the lightbox `←`/`→` step records, wheel/click zooms,
  `Esc` closes. Enter/single-letter shortcuts are ignored while a button or link is focused or
  a help/modal overlay is open.
- Dedupe destination: `--out` if given, else `<first root>/_photodedupe/dedupe`. Single root:
  `<dedupe-root>/<relative path>`. Multiple roots: `<dedupe-root>/<root-basename>/<relative path>`.
- Moves go through the shared safe mover (collision suffix, fsync manifest + summary, cross-FS
  copy) and can be undone live from the UI or later with `photodedupe undo <manifest>`. After a
  confirm or bulk apply the UI lists the exact moves performed and the exact `photodedupe undo
  <manifest>` command with a copy button.
- The UI is one embedded HTML page (`assets/review.html`, `include_str!`), vanilla JS, no CDN
  or external assets; the server is a small std `TcpListener` implementation on `127.0.0.1`
  only, threaded per connection.

#### `match` — Flow B (dry-run by default)

```sh
photodedupe match --organized ~/Photos/Organised --backlog ~/Photos/Backlog
photodedupe match --organized ~/Photos/Organised --backlog ~/Photos/Backlog --apply
photodedupe match --organized A --backlog B --apply --out /mnt/nas/dedupe
photodedupe match --organized A --backlog B --ui [--port N] [--no-open] [--out DIR]
```

- Refuses to run if the two trees overlap (canonical path check).
- Exact matches: identical sha256. Only these are moved, and only with `--apply`.
- Near matches: perceptual candidates found with exact multi-index hashing (8 × 8-bit pHash
  bands), verified by aspect ratio (within 10%), pHash Hamming distance (<= 10) and RGB MAD on
  the 16×16 thumbnail (looser for Hamming <= 4, stricter for 5..=10). They are never moved
  automatically.
- `--ui` prints the dry-run summary and serves the review UI with the near matches (organised
  copy left, backlog copy right) in the Near tab; confirming a group moves the non-kept copy
  through the same safe mover. `--ui` and `--apply` are mutually exclusive and refused together;
  exact matches stay CLI-only (`--apply`).
- Report shows, per match: organised file, backlog file(s), kind (`exact`/`near`), confidence
  (hamming + MAD), keep suggestion with a lexicographic reason (organised tree → earliest
  date → larger pixel count → larger size → cleaner path/more specific path) and reclaimable
  bytes. The dry run also prints the destination each would-be exact move would land at.
- Dedupe root default: `<backlog>/_photodedupe/dedupe` (or `--out`).
- `--apply` moves exact matches to `<dedupe-root>/<backlog-relative-path>` and writes
  `<dedupe-root>/_photodedupe/runs/<run-id>/moves.jsonl` (fsynced per line) plus
  `summary.txt`. Collisions get a suffix before the extension (`IMG_001__dup1.jpg`, checked
  case-insensitively). Flow B near moves use `<dedupe-root>/<backlog-relative-path>` as well;
  if a near review keeps the backlog copy instead, the organised file lands at
  `<dedupe-root>/<organized-basename>/<organized-relative-path>`.

#### Review UI HTTP API (local, token-protected)

| Method & path | Purpose |
| --- | --- |
| `GET /?token=…` | Embedded single-page UI |
| `GET /api/session` | Session JSON: groups (kind `exact`/`near`/`flowb_near`, state `open`/`resolved`/`skipped`, `dedupe_root`), records (`id`, `path`, `size`, `width`, `height`, `keep_suggested`, `keep_reason`, `badges`, `thumb_url`, `full_url`, `destination`, `role`, `exif_dt`), summary |
| `GET /thumb/<record-id>` | Cached 512px JPEG thumbnail (`<cache-dir>/thumbs/`) |
| `GET /file/<record-id>` | Original bytes; `Accept-Ranges: bytes`, 206 + `Content-Range` on `Range`, 200 otherwise; correct image/video `Content-Type` |
| `POST /api/group/<group-id>/resolve` | Body `{"keep": [record-id, …]}`; keeps exactly those, moves the rest via the shared mover, returns moved files, manifest path, `undo_command` + updated group/summary |
| `POST /api/group/<group-id>/skip` | Mark skipped (no moves) |
| `POST /api/exact/bulk` | Apply suggested keep to every open exact group in one manifest; returns counts + updated groups |
| `POST /api/undo` | Undo the last action (group or bulk); repeat to walk back; no-op when nothing is left |

Session state persists to `<cache-dir>/reviews/<session-id>.json` after every action, so
restarting the same review resumes with resolved/skipped groups intact. Each mutating action
writes a normal run manifest under `<dedupe-root>/_photodedupe/runs/<run-id>/` that `undo` can
also replay later from the CLI.

#### Where moved files go

`--out` sets the dedupe root (default `<first root>/_photodedupe/dedupe` for `review`,
`<backlog>/_photodedupe/dedupe` for `match`). Moved files keep their source tree:

- Flow A, single root: `<dedupe-root>/<relative path from the root>`
- Flow A, multiple roots: `<dedupe-root>/<root-basename>/<relative path from the root>`
- Flow B (`match`): `<dedupe-root>/<relative path from backlog>`; if a near review keeps the
  backlog copy instead, the organised file lands at
  `<dedupe-root>/<organized-basename>/<relative path from organized>`

Collisions get a numeric suffix before the extension (`IMG_001__dup1.jpg`, checked
case-insensitively). Every action writes a run manifest:

```sh
<dedupe-root>/_photodedupe/runs/<run-id>/moves.jsonl
```

and the same moves can be restored later with the exact undo command shown in the UI:

```sh
photodedupe undo <dedupe-root>/_photodedupe/runs/<run-id>/moves.jsonl
```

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
