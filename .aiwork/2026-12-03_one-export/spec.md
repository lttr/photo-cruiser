---
status: agent-done
references:
  - "Replaces the command of: ../2026-11-17_batch-export/spec.md"
---

# Spec: one `export` command

`pcr export` and `pcr export-tree` merge into one `pcr export`. It takes photos and
folders, and `--max-side` and `--quality` work for every input. `export-tree` is
removed, with no alias.

Why: exporting one photo for a web page (`--max-side 1920 --quality 80`) can't be done
today. `export` has `--quality` but no `--max-side`, and `render` has `--max-side` but a
fixed quality of 90. With one command there is one set of rules to learn and document.

Out of scope, decided on purpose: automatic or perceptual quality, `--target-size`, a
`--web` preset, removing metadata, WebP or AVIF output, a chroma sampling override.
Photo Cruiser stays a photo tool. Web graphics, WebP and removing metadata are left to
other tools (the user's `img-optimize` skill, which uses sharp).

## Command

```
pcr export <INPUT>... -o <OUT> [--starred] [--quality N] [--max-side N]
           [--edits FILE | --no-edits] [--json]
```

- `INPUT`: one or more photos and/or folders.
- **Defaults stay the archive preset** for every input: mozjpeg, progressive, quality 92
  (`ARCHIVE_QUALITY`), chroma sampling as in the original, longest side capped at
  4032 px (`MAX_SIDE`). A lower quality happens only when `--quality` asks for it.
  `--max-side 0` keeps every photo's size.
- The archive rules apply to a single photo too: edited photos render once from the
  original; an unedited JPEG within the size limit is copied byte for byte unless
  re-encoding makes it at least 20 % smaller; EXIF (upright), colour profile, star and
  file time carry over. Today's `export` always re-encodes at full size; that changes.
- `--starred` filters every input, including photos named directly.
- `--edits FILE` is allowed only with exactly one photo as input (usage error otherwise).
  `--no-edits` applies to all inputs.

## Output: file or folder

`-o` is a **file** when the input is exactly one photo and `OUT` ends in `.jpg`,
`.jpeg` or `.png`. Otherwise it is a **folder**.

- **File:** must not exist; an existing file is exit 2 `name_taken`, never overwritten
  (today's `export` overwrites; that changes). The parent folder must exist. `.png`
  writes a PNG (still capped by `--max-side`, never a byte copy); `.jpg`/`.jpeg` follow
  the archive rules above.
- **Folder:** created if missing (its parent must exist), must be empty if it exists:
  exit 2 `not_empty` otherwise, as today. Always JPEG.
  - A single folder input: its contents go straight into `OUT` with the same
    sub-folders, exactly as `export-tree DIR -o OUT` does today.
  - Several inputs: each folder becomes `OUT/<folder name>/` with its sub-folders, each
    photo goes into `OUT/` itself. Name clashes follow today's rule (the JPEG keeps the
    name, the other gets `name (2).jpg`, `renamed: true`); two folders with the same
    name get `name (2)/`.
  - A single photo with a folder `-o` (e.g. `-o out/`) lands in `OUT/<name>.jpg`.

Hidden folders, unreadable files (`unreadable` list plus the stderr warning), partial
failure (exit 4) and the JSON report stay as `export-tree` has them. The report is the
same shape for every call, also for one photo to a file; today's `export --json` shape
(`path`, `width`, `height`, `ops`) goes away.

## Where the code goes

- `crates/core/src/export_tree.rs` becomes the one export entry point (rename the
  module to `export_batch` or fold it into `export.rs`, whichever reads better). It
  takes a list of inputs and an output target; job planning, naming, copy-or-encode and
  the report stay as they are.
- `crates/cli/src/main.rs`: one `Export` subcommand, `ExportTree` deleted.
  `write_rendered` stays for `render` only.
- `crates/cli/src/skill.md`, `README.md` (the export section and the command list): one
  command, examples for archiving a folder and for one web-sized photo:
  `pcr export IMG.HEIC -o hero.jpg --max-side 1920 --quality 80`.
- Tests: move `crates/core/tests/export_tree.rs` cases over and add: one photo to a
  file (JPEG copy, JPEG re-encode with `--quality`, PNG), `--max-side` on a single
  photo, an existing output file refused, several inputs (files and folders, clashes),
  `--edits` with two inputs refused, `--starred` on a named photo. CLI tests in
  `crates/cli/tests/cli.rs` for exit codes and the JSON shape.

## Done when

- `just verify` passes.
- By hand, on copies in `/tmp/photo-cruiser/`: one HEIC to `hero.jpg` with
  `--max-side 1920 --quality 80` gives a 1920 px JPEG with EXIF and profile; a folder
  export matches what `export-tree` produced before (same files, names, sizes) on
  `fixtures/`; `pcr export-tree` is gone from `pcr --help`.
- `pcr skill` output describes only the new command.

## Implementation notes

- Core: `export_tree.rs` renamed to `export_batch.rs`; entry point `export_batch::export(inputs, output, opts)`,
  with `Options::edits` (`Edits::Own` / `None` / `Stack`). `--edits` with anything but one photo is checked in
  the CLI (exit 1 `usage`).
- Report: `source` (one folder) became `inputs` (absolute paths, in order); everything else is unchanged.
- A single photo that fails (e.g. a crop outside the image) is now exit 4 with the error in the report, not
  exit 3, as the spec's "same report for every call" implies.
- A PNG output's star goes into a `<out>.png.xmp` sidecar, written after the rename. The report's `sampling`
  for a PNG is `4:4:4`.
- `name_taken` message made neutral ("already exists; it is never overwritten"), since export uses it too.
- By hand: no HEVC encoder on this machine, so the large-photo check used a 4032×3024 AVIF (same libheif
  path) with EXIF and an sRGB profile: `--max-side 1920 --quality 80` gave a 1920×1440 JPEG with EXIF
  (orientation 1) and the profile. Fixture HEIC to a file also checked. Folder export on a copy of
  `fixtures/` is byte-identical to the old `export-tree` (23 files).
