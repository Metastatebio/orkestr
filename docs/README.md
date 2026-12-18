# docs

## Purpose

Product, architecture, operations and security documentation. `architecture/` holds the target architecture decisions and the generated code map.

## Entry points

- `architecture/README.md` and `architecture/MAP.md`
- `adr/` (earlier decisions)
- `release-train.md`, `quickstart.md`

## Depends on / used by

Depends on: nothing. Used by: all components link here; `tools/gen_code_map.py` reads it.

## Invariants

- Describe current behavior; no history or ticket references in prose.
- `architecture/MAP.md` indexes the generated pages in `architecture/map/`.
  The generator removes obsolete pages from that directory. Area, app and crate
  READMEs can declare owners in an optional `## Owners` section. A dash in the
  map indicates that the README has no declared owner.

## How to test

`python3 -I -S -B tools/gen_code_map.py --check`
