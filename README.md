# photodedupe

Find and safely collapse duplicate photos (and later videos) across directory trees where
file names, timestamps and metadata differ.

Two flows:

- **Flow A — `review <dir...>`**: scan a tree, group duplicate photos, show each group in a
  local browser UI with paths and a suggested keep, let you pick what stays; the rest is moved
  to a dedupe directory.
- **Flow B — `match --organized <dir> --backlog <dir>`**: find photos in the backlog tree that
  already exist in the organised tree. Exact copies are moved (with `--apply`); perceptual
  matches are reviewed in the same UI (`--ui`).

"Remove" always means move to a dedupe directory. Nothing is ever deleted.
