"""Drop the met ratchet entries and update docs/v2 names of moved files. Usage: after_regroup.py BASE"""
import json, re, subprocess, sys
from pathlib import Path
def git(*a): return subprocess.run(['git', *a], check=True, capture_output=True, text=True).stdout
S, D = 'apps/server/src/', 'crates/store-sqlite/src/'
met = {S + 'owned_execution', S + 'window_runtime', D + 'ledger', D + 'production_runtime', D + 'production_runtime/execution_window'}
p = Path('tools/rust-module-sizes.json'); sizes = json.loads(p.read_text())
assert met <= set(sizes), 'ratchet entries changed'
p.write_text(json.dumps({k: v for k, v in sizes.items() if k not in met}, indent=2) + '\n')
names = dict(tuple(x.split('/src/', 1)[1] for x in l.split('\t')[1:]) for l in
             git('diff', '-M', '--name-status', '--diff-filter=R', sys.argv[1], 'HEAD').splitlines())
rx = re.compile(r'(?<![A-Za-z0-9_])(' + '|'.join(map(re.escape, sorted(names, key=len, reverse=True))) + r')(?![A-Za-z0-9_])')
for f in git('ls-files', 'docs/v2/*.md').split():
    t = Path(f).read_text(); u = rx.sub(lambda m: names[m[1]], t)
    if u != t: Path(f).write_text(u); print('docs', f)
