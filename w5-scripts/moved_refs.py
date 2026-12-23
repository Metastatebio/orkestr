"""List text that still names a moved file at its old place. Usage: moved_refs.py BASE HEAD [GREP_REPO GREP_REF]"""
import subprocess, sys
def git(r, *a): return subprocess.run(['git', '-C', r, *a], check=True, capture_output=True, text=True).stdout
base, head = sys.argv[1:3]; repo, ref = (sys.argv[3:5] if len(sys.argv) > 3 else ('.', head))
old = [l.split('\t')[1] for l in git('.', 'diff', '-M', '--name-status', '--diff-filter=R', base, head).splitlines()]
need = {o.split('/src/', 1)[1]: o for o in old}
text = subprocess.run(['git', '-C', repo, 'grep', '-nIF', '-f', '-', ref], input='\n'.join(need), capture_output=True, text=True).stdout
print(len(old), 'moved files'); print('\n'.join(l.split(':', 1)[1][:230] for l in text.splitlines()) or 'no references')
