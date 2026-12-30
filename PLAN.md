# photodedupe — design & phases

Owner: jarrod. Repo: `~/code/projects/photodedupe`. Stack: **Rust** (cargo 1.92 present, gcc 16 present).
Target: local tool run on the laptop (not hosted). Single binary `photodedupe`.

## Stack

- Rust, cargo edition 2024.
- Crates (pure-Rust where possible): `clap` (derive), `walkdir`, `rayon`, `sha2`, `image`
  (jpeg/png/gif/webp/tiff), `kamadak-exif` (EXIF orientation + DateTimeOriginal),
  `rusqlite` (feature `bundled`; gcc is present), `serde`/`serde_json` (manifest),
  later P1: `tiny_http` + `include_str!` static assets (no npm build).
- Video (P2): shell out to `ffmpeg` / `ffprobe` (already on the box).
- HEIC: out for now (owner has ~none; if added later it needs libheif).
- No Python, no JS build step.

## Data model (SQLite cache on local SSD)

Cache DB, thumbnails (`thumbs/<sha256>.jpg`) and review sessions (`reviews/<session-id>.json`)
under `~/.cache/photodedupe/` — never on the NAS. A session id is derived from the flow, roots
and dedupe root, so restarting the same review resumes its group states and undo stack.

`files` table: `path` PK, `size`, `mtime_sec`, `sha256`, `phash`, `rgb16` BLOB (16x16x3 = 768 bytes),
`width`, `height`, `exif_dt` (nullable text), `status` (ok|skipped), `skip_reason`, `indexed_at`.
Cache hit: same path, same size, |mtime_sec difference| <= 2. No inode in the key.

## Scanning

- Walk each directory tree with `walkdir` (don't follow symlinks).
- Skip: hidden files/dirs (`.*`, catches macOS `._*` AppleDouble), `@eaDir`, `#recycle`,
  `@Recycle`, `.@__thumb`, `lost+found`, zero-byte files, `_photodedupe` dirs, and the dedupe root.
- Read each file's bytes once into memory -> sha256 -> decode from the in-memory buffer
  (no second read). Cap concurrency (default 4 workers) so spinning disks don't thrash.
- If sha256 already exists in the DB, reuse its perceptual fingerprint; skip decode.
- Decode: read EXIF orientation, `image` crate decode, apply orientation, downscale.
- Per-file errors (corrupt JPEG, read error) are caught, recorded as `skipped`, and reported —
  never abort a scan.
- RAW files (`.cr2 .nef .arw .dng`) and video files: counted/reported as skipped in P0, not indexed.
- Incremental: rescanning an unchanged tree does no decodes.
- Pre-flight summary printed before UI/apply: files, unique, exact groups, near groups,
  reclaimable bytes, skipped (corrupt / RAW / video), plus a warning if dedupe root `st_dev`
  differs from source `st_dev`.

## Fingerprints

- Exact: `sha256` of raw bytes.
- Perceptual: EXIF-rotated grayscale 32x32 -> DCT-II pHash, 64 bits (compute the 8x8 low
  frequencies with a fixed 8x32 basis matrix, take median of the 64 coefficients, bits = coeff > median).
  No external pHash crate needed.
- `rgb16`: 16x16 RGB thumbnail stored as a 768-byte BLOB — used for colour gating and pixel MAD
  verification entirely in RAM, without re-reading source files.

## Grouping (no union-find)

1. Collapse **exact** sha256 groups first.
2. Perceptual grouping runs on unique images only, then expands to include exact copies.
3. Edge gate: aspect ratio within 10%, pHash Hamming distance <= 10, and RGB MAD on the 16x16 thumbs
   (looser threshold when Hamming <= 4, stricter when 5..=10).
4. **Star / greedy medoid clustering**: sort candidates (organised tree first, then higher pixel
   count), each photo joins an existing cluster only if it passes the gate against that cluster's
   **seed**; cap group size at 20. Deterministic.
5. Exact groups and Near-Duplicate groups are separate in reports and UI.

## Keep recommendation (lexicographic, transparent, shown in UI)

1. Inside an organised tree (when the user provided one) — first key, per owner's rule.
2. EXIF `DateTimeOriginal` only: when both have it, the earlier one wins; when only one has it,
   the one with EXIF wins (originals carry metadata; messenger/dump copies usually strip it);
   when neither has it the key ties. Path year and file mtime are **not** used for ranking.
3. Larger pixel count (images within ~5% of the max are treated as equal on this key).
4. Larger file size (less recompression).
5. Cleaner path first, then **more specific path**: junk markers outrank depth, so a path with
   junk loses even if deeper; at equal junk, the path with **more components** wins
   (`holidays/2015/nz` beats `holidays/2015` beats `holidays`).
   Junk markers: directory/file segments `whatsapp`, `telegram`, `messenger`, `signal`, `dcim`,
   `dump`, `backup`, `temp`, `tmp`, `.trash`, `download`, `downloads`, plus `copy of` and
   `(1)`-style copy suffixes. Reasons name the cause, e.g.
   `more specific path (5 vs 4 levels)` or `cleaner path (junk dir 'whatsapp')`.

Never auto-applied for perceptual/near groups. Show the winning reason.

## Flow B — `match --organized <dir> --backlog <dir>`

- Refuse to run if the two trees overlap (compare canonical paths).
- Candidate lookup: exact Multi-Index Hashing — split the 64-bit pHash into 8 x 8-bit bands in
  hash maps, then verify candidates with Hamming + RGB MAD. No approximation, no O(n^2).
- `--apply` moves **exact sha256 matches only**.
- Perceptual matches go to `--ui` (the same review UI: left = organised copy, right = backlog copy).
- Backlog-internal duplicates are deliberately left for a later Flow A pass.

## Flow A — `review <dir...>`

- Browser UI on 127.0.0.1 only (no external assets, no outbound network; all HTML/CSS/JS embedded).
  Not a hosted service — JS/CSS never come from a CDN.
- Threaded server; thumbnails 512px cached under `~/.cache/photodedupe/thumbs/`.
- Exact tab: confirmed bulk-apply (move all exact duplicates in one go).
- Near tab: multi-keep checkboxes (can keep 2 of 4), Keep All / Skip, keyboard shortcuts,
  live undo, suggested-keep badge with reason.
- Full-res zoom lightbox.
- Companion warning badge when a file has a sibling `.MOV` / `.AAE` with the same stem
  (Live Photo), so halves are not silently orphaned.

## Safety

- Never delete. Move within the same filesystem = `rename`. Cross-filesystem = copy to
  `<dst>/.tmp.<uuid>`, fsync, verify sha256, copy permissions/mtime, atomic `rename`, then
  `unlink` the source.
- Dedupe root default: `<backlog-or-scan-root>/_photodedupe/dedupe` (or `--out`); warn loudly if
  its `st_dev` differs from the source's.
- **Moved files keep their full source tree**: `<out>/<path relative to the root passed on the CLI>`.
  So a file at `/dumps/2014/phone/DCIM/IMG_001.jpg` moved with `--backlog /dumps` lands at
  `<out>/2014/phone/DCIM/IMG_001.jpg` — you can still see where it came from by browsing the dedupe
  dir. With several roots (Flow A `review dir1 dir2`), add the root's basename:
  `<out>/<root-basename>/<relative path>` so roots cannot collide. The manifest also records src/dst.
- Collisions: insert suffix before the extension (`IMG_001__dup1.jpg`), check case-insensitively.
- Manifest at `<dedupe-root>/_photodedupe/runs/<run-id>/moves.jsonl` (fsync per line) +
  `summary.txt`. Fields: `run_id`, `ts`, `src`, `dst`, `sha256`, `size`, `matched_against`, `reason`.
- `undo <manifest>`: replay in reverse order; refuse to overwrite an existing file at `src`;
  verify the destination hash/size first; log undo events so a second undo is a no-op.
- Dry-run is the default for every mutating command; `--apply` is explicit.
- `_photodedupe` dirs are excluded from all scans.

## Phases

### P0 — scanner, cache, grouping, Flow B CLI, mover, undo
Deliverables:
- cargo project, binary `photodedupe`, subcommands `scan`, `match`, `undo`.
- incremental SQLite scanner as above (junk exclusions, single read, sha256 short-circuit,
  64-bit pHash, rgb16 blob, skipped table).
- grouper (exact + star clustering).
- Flow B `match --organized --backlog` dry-run report (exact + perceptual counts, reclaimable bytes,
  keep suggestion + reason).
- `match --apply` moves exact matches only; safe mover + manifest.
- `undo`.
- unit tests for pHash, gating, clustering, path/collision handling, manifest undo.
Acceptance:
- resumable scan on a real directory tree; rescanning hits the cache with zero decodes;
- dry-run default; `match --apply` then `undo` round-trips 100% byte-identically and never overwrites;
- corrupt files are skipped and reported, scan does not abort;
- `cargo test` green, `cargo clippy` clean.

### P1 — review web UI (Flow A + Flow B perceptual) — implemented
- `review <dir...>` and `match --ui` sharing a small std `TcpListener` HTTP/1.1 server on
  `127.0.0.1` only (no new crate; the task allowed tiny_http or a std server). All HTML/CSS/JS
  is embedded from `assets/review.html` via `include_str!`; no CDN, no external URLs.
- Per-run 32-hex token required on the page (`?token=`) and API calls (`X-PD-Token` header or
  JSON/query token); mutations without it are 403. Endpoints: `GET /`, `GET /api/session`,
  `GET /thumb/<id>` (512px cached JPEG under `<cache>/thumbs/`), `GET /file/<id>` (original
  bytes with `Accept-Ranges: bytes` + 206 Range support for zoom/video), `POST
  /api/group/<id>/resolve`, `POST /api/group/<id>/skip`, `POST /api/exact/bulk`, `POST
  /api/undo`. Threaded per connection so thumbnails do not block actions.
- Exact tab with confirmed bulk apply; Near tab with multi-keep checkboxes, Confirm/Skip,
  lightbox (image zoom/scroll, `<video>` for video mime types, arrow keys between records),
  suggested-keep badge + reason, companion `.MOV`/`.AAE` badge, live undo (stack of run
  manifests), keyboard shortcuts (`1`–`9`, Enter, `s`, `z`, `j`/`k`/arrows, `?`).
- Session state persisted after every action to `<cache>/reviews/<session-id>.json`; restarting
  the same review resumes resolved/skipped groups and the undo stack. Session groups use
  `kind`: `exact` | `near` | `flowb_near`, `state`: `open` | `resolved` | `skipped`.
- Flow A dedupe layout: `<out>` or `<first root>/_photodedupe/dedupe`; single root
  `<dedupe>/<rel>`, multiple roots `<dedupe>/<root-basename>/<rel>`. Flow B near moves backlog
  files to `<dedupe>/<backlog-rel>` (if the backlog copy is kept instead, the organised file
  lands under `<dedupe>/<organized-basename>/<organized-rel>`). All moves reuse the shared safe
  mover and write a normal run manifest + summary.
- Acceptance: HEIC-free corpus; WhatsApp-recompressed vs original pair reviewable; zero source
  file reads during grouping (all from cache/thumbs).

### P2 — video + Live Photo polish
- `.mp4 .mov .m4v .3gp .avi`: exact sha256 first; `ffprobe` duration buckets (+/-2% or +/-1s);
  3-5 interior keyframes via `ffmpeg` (skip first/last 5%) -> median frame pHash distance.
- Video comparison in the browser UI (HTML5 `<video>` — no GUI library needed):
  - poster frame + a few keyframe thumbs via `ffmpeg` for the grid;
  - click to play/scrub in the lightbox: the server must serve files with HTTP Range support
    (`Accept-Ranges`, 206) so video streams and seeks;
  - codec caveat: browsers play H.264/AAC mp4; HEVC/odd codecs may not — fall back to a cached
    480p H.264 proxy clip transcoded by `ffmpeg` (already installed);
  - md5-of-video / size / duration shown next to the player.
- Live Photo paired move; EXIF date/camera in lightbox.

## Non-goals

- Rotated-90 copies whose EXIF was stripped (optional later `--check-rotations`).
- RAW files (counted/reported only).
- Automatic moves on perceptual matches.
- HEIC (unless added later with libheif).
- The follow-up "organise/categorise photos" pass (personal/meme/tax) — separate future tool.
