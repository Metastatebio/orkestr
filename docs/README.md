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
- `architecture/MAP.md` is generated, never hand-edited.

## How to test

`python3 -I -S -B tools/gen_code_map.py --check`
