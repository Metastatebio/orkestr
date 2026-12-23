"""Regroup Rust source files of one module directory without changing the module tree.

Usage: regroup.py CRATE_DIR TARGET_DIR GROUPS_JSON [--apply]
GROUPS_JSON maps group directory names to lists of top-level module names of
the module that owns TARGET_DIR. Every module keeps its module path; only file
locations and `#[path]` attributes change. Relative include paths in moved
files are rewritten to point at the same files.
"""
import json, os, re, subprocess, sys
from pathlib import Path
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import modtree

crate, target = sys.argv[1], os.path.normpath(sys.argv[2])
groups = json.loads(Path(sys.argv[3]).read_text()) if sys.argv[3] != '-' else {}
apply = '--apply' in sys.argv
conventional_mode = '--conventional' in sys.argv
os.chdir(crate)
roots = [r for r in ('src/lib.rs', 'src/main.rs') if os.path.exists(r)]
modules, by_file, nested = modtree.build(roots)
if [n for n in nested if n[0].startswith(target + '/')]:
    raise SystemExit(f'nested file module declarations under {target}: {nested}')

owner = by_file.get(os.path.join(target, 'mod.rs')) or by_file.get(target + '.rs')
if owner is None:
    raise SystemExit('no module owns ' + target)
group_of = {name: g for g, names in groups.items() for name in names}
unknown = set(group_of) - {c.decl.name for c in owner.children}
if unknown:
    raise SystemExit(f'unknown top-level modules: {sorted(unknown)}')


def children_dir(mod, file=None, modrs=None):
    file = file or mod.file
    modrs = mod.modrs if modrs is None else modrs
    return os.path.dirname(file) if modrs else os.path.join(os.path.dirname(file), Path(file).stem)


def in_dir(path, directory):
    return path == directory or path.startswith(directory + '/')


TEST_NAME = re.compile(r'(?:^|_)tests?(?:_|$)')


def test_preserving_name(d):
    """Module-named file, unless that would hide that the file holds tests."""
    stem = Path(d.file).stem
    if TEST_NAME.search(stem) and not TEST_NAME.search(d.decl.name):
        return os.path.basename(d.file)
    return d.decl.name + '.rs'


new = {}       # module -> new file
for c in owner.children:
    g = group_of.get(c.decl.name)
    base = os.path.join(target, g) if g else target
    old_cd = children_dir(c) if (not c.modrs or os.path.basename(c.file) == 'mod.rs') else None
    if os.path.basename(c.file) == 'mod.rs':
        new_c = os.path.join(base, c.decl.name, 'mod.rs')
    elif os.path.dirname(c.file) == target:
        new_c = os.path.join(base, c.decl.name + '.rs')
    else:
        new_c = c.file  # lives outside the directory; leave alone
    new[c] = new_c
    new_cd = os.path.join(base, c.decl.name)

    def walk(p):
        for d in p.children:
            if old_cd and in_dir(d.file, old_cd):
                new[d] = os.path.join(new_cd, os.path.relpath(d.file, old_cd))
            elif g and in_dir(d.file, target):
                # Grouped: other descendants keep their place relative to the
                # directory, inside the group (flat files land beside the module).
                new[d] = os.path.join(base, os.path.relpath(d.file, target))
            elif os.path.dirname(d.file) == target and conventional_mode:
                # Every module file under its parent's module directory, named
                # after the module, so no `#[path]` is needed.
                parent_dir = new_cd if p is c else os.path.join(os.path.dirname(new[p]), Path(new[p]).stem)
                new[d] = os.path.join(parent_dir, test_preserving_name(d))
            elif os.path.dirname(d.file) == target:
                if p is c:
                    name = test_preserving_name(d)
                else:
                    name = os.path.basename(d.file)
                    prefix = c.decl.name + '_'
                    if name.startswith(prefix) and len(name) > len(prefix) + 3:
                        name = name[len(prefix):]
                new[d] = os.path.join(new_cd, name)
            else:
                new[d] = d.file
            walk(d)
    walk(c)

moves = {m.file: f for m, f in new.items() if m.file != f}

# Data files travel with their module: everything tracked under a moved module
# directory, and files included only from a module in the same directory.
tracked = set(subprocess.check_output(['git', 'ls-files', target]).decode().split())
data_moves = {}
for m, f in new.items():
    if m.file == f or m.decl is None:
        continue
    if not m.modrs or os.path.basename(m.file) == 'mod.rs':
        old_dir = children_dir(m)
        new_dir = os.path.join(os.path.dirname(f), Path(f).stem) if os.path.basename(m.file) != 'mod.rs' else os.path.dirname(f)
        for path in tracked:
            if in_dir(path, old_dir) and not path.endswith('.rs'):
                data_moves[path] = os.path.join(new_dir, os.path.relpath(path, old_dir))
INCLUDE_TARGET = re.compile(r'(?:include_str!|include_bytes!|include!)\(\s*"([^"/][^"]*)"')
for old_file, dest in list(moves.items()):
    for rel in INCLUDE_TARGET.findall(Path(old_file).read_text(encoding='utf-8')):
        resolved = os.path.normpath(os.path.join(os.path.dirname(old_file), rel))
        if (not resolved.endswith('.rs') and os.path.dirname(resolved) == os.path.dirname(old_file)
                and os.path.dirname(resolved) == target and resolved not in data_moves):
            data_moves[resolved] = os.path.join(os.path.dirname(dest), os.path.basename(resolved))
moves.update(data_moves)
targets = list(moves.values())
if len(set(targets)) != len(targets):
    dup = sorted({t for t in targets if targets.count(t) > 1})
    raise SystemExit(f'colliding destinations: {dup}')
unmoved = {m.file for m in modules} - set(moves)
clash = [t for t in targets if t in unmoved or (os.path.exists(t) and t not in moves)]
if clash:
    raise SystemExit(f'destinations already exist: {clash}')


def location(m):
    return new.get(m, m.file)

# Recompute every declaration top-down with the new mod-rs status of each parent.
status = {}
edits = {}     # parent new file -> list of (decl, new path attr or None)
order = list(roots)
queue = [by_file[r] for r in roots]
for r in queue:
    status[r] = True
while queue:
    p = queue.pop(0)
    p_new = location(p)
    for c in p.children:
        c_new = location(c)
        if p_new == p.file and c_new == c.file and status[p] == p.modrs:
            # Nothing about this declaration changed; leave it exactly as is.
            status[c] = c.modrs
            queue.append(c)
            continue
        cd = children_dir(p, p_new, status[p])
        conventional = {os.path.join(cd, c.decl.name + '.rs'), os.path.join(cd, c.decl.name, 'mod.rs')}
        if c_new in conventional:
            attr, modrs = None, os.path.basename(c_new) == 'mod.rs'
        else:
            attr, modrs = os.path.relpath(c_new, os.path.dirname(p_new)), True
        status[c] = modrs
        if attr != c.decl.path_value or p_new != p.file or c_new != c.file:
            edits.setdefault(p, []).append((c.decl, attr))
        queue.append(c)

changed_decls = sum(1 for p, items in edits.items() for d, a in items if a != d.path_value)
print(f'moves {len(moves)}, attribute changes {changed_decls}')
for old, dest in sorted(moves.items()):
    print(f'  {old} -> {dest}')

INCLUDE = re.compile(r'(include_str!|include_bytes!|include!)\(\s*"([^"]+)"')


def rewrite_includes(old, dest, text):
    def repl(m):
        rel = m.group(2)
        if rel.startswith('/') or 'CARGO' in rel:
            return m.group(0)
        resolved = os.path.normpath(os.path.join(os.path.dirname(old), rel))
        resolved = moves.get(resolved, resolved)
        if not os.path.exists(resolved) and resolved not in moves.values():
            raise SystemExit(f'unresolvable include {rel} in {old}')
        return f'{m.group(1)}("{os.path.relpath(resolved, os.path.dirname(dest))}"'
    return INCLUDE.sub(repl, text)

if not apply:
    sys.exit(0)

# Rewrite declarations in parent files (before moving, at old paths).
for p, items in edits.items():
    lines = Path(p.file).read_text(encoding='utf-8').split('\n')
    # Apply bottom-up so earlier line numbers stay valid.
    for d, attr in sorted(items, key=lambda item: -item[0].line):
        if d.path_line is not None:
            if attr is None:
                del lines[d.path_line]
            else:
                lines[d.path_line] = f'#[path = "{attr}"]'
        elif attr is not None:
            lines.insert(d.line, f'#[path = "{attr}"]')
    Path(p.file).write_text('\n'.join(lines), encoding='utf-8')
# Relative includes in every file whose location changes.
for old, dest in moves.items():
    if not old.endswith('.rs'):
        continue
    text = Path(old).read_text(encoding='utf-8')
    updated = rewrite_includes(old, dest, text)
    if updated != text:
        Path(old).write_text(updated, encoding='utf-8')
for old, dest in sorted(moves.items()):
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    subprocess.run(['git', 'mv', old, dest], check=True)
print('applied')
