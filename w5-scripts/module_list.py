"""Print every module path with its attributes-free declaration and the content hash of its file, without #[path] and include lines."""
import hashlib, os, re, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__))); import modtree
os.chdir(sys.argv[1]); mods = modtree.build([r for r in ('src/lib.rs', 'src/main.rs') if os.path.exists(r)])[0]
for m in sorted(mods, key=lambda m: m.modpath):
    t = re.sub(r'^\s*#\[path = "[^"]*"\]\n', '', open(m.file).read(), flags=re.M)
    t = re.sub(r'(include(?:_str|_bytes)?!)\(\s*"[^"]*?([^"/]+)",?\s*\)', r'\1("\2")', t)
    t = re.sub(r'\s+', '', t).replace(',)', ')').replace(',]', ']')  # rustfmt rewrapping
    print(m.modpath, hashlib.sha256(t.encode()).hexdigest()[:16])
