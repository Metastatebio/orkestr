"""Resolve the known cherry-pick conflicts of the W5 path commits; stop on any other one."""
import re, subprocess, sys
from pathlib import Path
def git(*a): return subprocess.run(['git', *a], check=True, capture_output=True, text=True).stdout
HUNK = re.compile(r'<<<<<<< [^\n]*\n(.*?)(?:\|\|\|\|\|\|\| [^\n]*\n.*?)?=======\n(.*?)>>>>>>> [^\n]*\n', re.S)
def workflow(ours, theirs):
    """The integration side of a path filter, with the core/ layout applied."""
    out = []
    for l in ours.splitlines(True):
        if not re.match(r'\s*paths: \[', l):
            if l not in theirs: return None  # only path filters may differ
            out.append(l); continue
        l = l.replace("'crates/**'", "'core/**'").replace("'vendor/**', ", '').replace("'Cargo.*', ", '')
        out.append(l)
    return ''.join(out)
unknown = []
for n in git('diff', '--name-only', '--diff-filter=U').split():
    if n.startswith('docs/architecture/map/') or n == 'docs/architecture/MAP.md':
        try: git('checkout', '--ours', '--', n); git('add', '--', n)
        except subprocess.CalledProcessError: git('rm', '-qf', '--', n)
        if Path(n).name in ('crates.md', 'vendor.md') and Path(n).exists(): git('rm', '-qf', '--', n)
        print('  generated:', n); continue
    if n.startswith('.github/workflows/v2-'):
        s, bad = Path(n).read_text(), []
        def fix(m):
            r = workflow(m[1], m[2]); bad.append(m[0]) if r is None else None; return r or m[0]
        s = HUNK.sub(fix, s)
        if not bad:
            Path(n).write_text(s); git('add', '--', n); print('  path filter:', n); continue
    unknown.append(n)
if unknown: sys.exit(f'unresolved: {unknown}')
