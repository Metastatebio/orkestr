"""After the scripted moves: rewrite old-layout paths in lines added since the first move, and
check that every Rust include/#[path] and manifest-relative literal resolves. Run in the worktree."""
import os, re, subprocess, sys
from pathlib import Path
FIRST = '92d8a32111014738c8d6cee0aae23a9cc6e7e495'
base, step = sys.argv[1], sys.argv[2]
def git(*a): return subprocess.run(['git', *a], check=True, capture_output=True, text=True).stdout
CR = 'application|mail-reader|orkestr-domain|orkestr-runtime|restricted|store-sqlite'
OLD = re.compile(rf'(?<![A-Za-z0-9_@.-])(?<!core/)(?<!dist/server/)(apps/server|crates/contracts|crates/(?:{CR})|vendor/sqlx-sqlite[-0-9.]*)(?![A-Za-z0-9_-])')
KEEP = ('docs/architecture/map/', 'docs/releases/', 'docs/release-evidence/', 'provider-broker/', 'compat/v1_runtime/', 'packaging/service/', 'CHANGELOG', 'packaging/release/')
def new(p): return {'apps/server': 'core/server', 'crates/contracts': 'core/contracts'}.get(p, 'core/' + p)
bad = 0
def moved(p):
    for a, b in (('apps/server/', 'core/server/'), ('crates/contracts/', 'core/contracts/'), ('crates/', 'core/crates/'), ('vendor/', 'core/vendor/')):
        if p.startswith(a): return b + p[len(a):]
    return 'core/' + p if p in ('Cargo.toml', 'Cargo.lock') else p
if step == '194':
    cur, line = None, 0
    for l in git('diff', '-U0', '--no-renames', FIRST, base).splitlines():
        if l.startswith('+++ '): cur = l[6:] if l[4:] != '/dev/null' else None
        elif l.startswith('+') and cur:
            t = l[1:]
            if not OLD.search(t): continue
            p = Path(moved(cur))
            if str(p).startswith(KEEP): print('  KEEP', cur, t.strip()[:120]); continue
            if re.search(r'\.(ts|js|mjs)\b', OLD.split(t)[-1][:80]): print('  V1? ', cur, t.strip()[:120]); continue
            s = p.read_text(); u = OLD.sub(lambda m: new(m[1]), t)
            if t + '\n' in s: p.write_text(s.replace(t + '\n', u + '\n')); print('  FIX ', p, u.strip()[:120])
            elif u in s: pass
            else: print('  SEE ', p, t.strip()[:120])
# server code that reached apps/ui as a sibling directory
for f in git('ls-files', 'core/server').split('\n'):
    if not f.endswith('.rs'): continue
    s = Path(f).read_text()
    def rel(m): return m[1] + '../' * (len(m[2]) // 3 + 1) + 'apps/ui/' if not os.path.exists(os.path.join(os.path.dirname(f), m[2] + 'ui/' + m[3])) else m[0]
    u = re.sub(r'(include_str!\(\s*")((?:\.\./)+)ui/(?=([^"]+)")', rel, s)
    u = re.sub(r'(env!\("CARGO_MANIFEST_DIR"\)\)\s*\.join\(\s*")\.\./ui/', r'\1../../apps/ui/', u)
    if u != s: Path(f).write_text(u); print('  FIX ', f, 'apps/ui sibling path')
# every literal resolves
INC = re.compile(r'(?:include_str!|include_bytes!|include!)\(\s*"([^"]+)"|^#\[path = "([^"]+)"\]', re.M)
MAN = re.compile(r'env!\("CARGO_MANIFEST_DIR"\)\s*,\s*"([^"]+)"|env!\("CARGO_MANIFEST_DIR"\)\)\s*\.join\(\s*"([^"]+)"')
n = 0
for f in git('ls-files', 'core', 'apps/ui').split('\n'):
    if not f.endswith('.rs') or f.startswith('core/vendor'): continue
    s = Path(f).read_text(); d = os.path.dirname(f); pkg = re.match(r'core/crates/[^/]+|core/[^/]+|apps/ui', f)[0]
    for rx, root in ((INC, d), (MAN, pkg)):
        for m in rx.finditer(s):
            r = m[1] or m[2]; n += 1
            if not os.path.exists(os.path.join(root, r.lstrip('/') if root == pkg else r)):
                old = 1; ln = s.count('\n', 0, m.start()) + 1
                print(f'  MISSING {f}:{ln} {r}'); bad += 1
print(f'  {n} literals, {bad} missing')
