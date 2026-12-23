"""Parse the file-module tree of a Rust crate (top-level `mod x;` declarations only)."""
import os, re, sys
from pathlib import Path

DECL = re.compile(r'^(pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;\s*$')
PATH_ATTR = re.compile(r'^#\[path\s*=\s*"([^"]+)"\]\s*$')
ATTR_LINE = re.compile(r'^(#\[|///|\s|\)|\])')


class Decl:
    def __init__(self, parent, line, name, path_line, path_value, attr_start):
        self.parent, self.line, self.name = parent, line, name
        self.path_line, self.path_value, self.attr_start = path_line, path_value, attr_start
        self.child = None


class Module:
    def __init__(self, file, modrs, decl=None, modpath=''):
        self.file, self.modrs, self.decl, self.modpath = file, modrs, decl, modpath
        self.children = []


def declarations(file):
    lines = Path(file).read_text(encoding='utf-8').split('\n')
    found, nested = [], []
    for i, line in enumerate(lines):
        m = DECL.match(line)
        if not m:
            if re.match(r'^\s+(pub(\([^)]*\))?\s+)?mod\s+\w+\s*;', line):
                nested.append(i)
            continue
        j, path_line, path_value = i - 1, None, None
        while j >= 0 and lines[j] and ATTR_LINE.match(lines[j]) and not lines[j].startswith('    '):
            pm = PATH_ATTR.match(lines[j])
            if pm:
                path_line, path_value = j, pm.group(1)
            if 'cfg_attr' in lines[j] and 'path' in lines[j]:
                raise SystemExit(f'cfg_attr path in {file}:{j+1}')
            j -= 1
        found.append(Decl(file, i, m.group(2), path_line, path_value, j + 1))
    return found, nested


def build(root_files):
    modules, by_file, nested_all = [], {}, []
    stack = []
    for root in root_files:
        m = Module(os.path.normpath(root), True, None, Path(root).stem)
        stack.append(m); modules.append(m)
    while stack:
        mod = stack.pop()
        if mod.file in by_file:
            raise SystemExit(f'file loaded twice: {mod.file}')
        by_file[mod.file] = mod
        decls, nested = declarations(mod.file)
        nested_all += [(mod.file, n) for n in nested]
        for d in decls:
            here = os.path.dirname(mod.file)
            if d.path_value:
                f = os.path.normpath(os.path.join(here, d.path_value)); modrs = True
            else:
                base = here if mod.modrs else os.path.join(here, Path(mod.file).stem)
                f = os.path.join(base, d.name + '.rs')
                if not os.path.exists(f):
                    f = os.path.join(base, d.name, 'mod.rs')
                f = os.path.normpath(f); modrs = os.path.basename(f) == 'mod.rs'
            if not os.path.exists(f):
                continue  # cfg-gated platform file or generated; reported by caller if needed
            child = Module(f, modrs, d, mod.modpath + '::' + d.name)
            d.child = child
            mod.children.append(child)
            modules.append(child)
            stack.append(child)
    return modules, by_file, nested_all


if __name__ == '__main__':
    crate, prefix = sys.argv[1], sys.argv[2]
    os.chdir(crate)
    roots = [r for r in ('src/lib.rs', 'src/main.rs') if os.path.exists(r)]
    modules, by_file, nested = build(roots)
    for m in sorted(modules, key=lambda m: m.file):
        if m.file.startswith(prefix):
            tag = 'P' if m.decl and m.decl.path_value else ' '
            print(f'{tag} {m.file:70s} {m.modpath}')
    for f, n in nested:
        if f.startswith(prefix):
            print('NESTED-DECL', f, n + 1)
