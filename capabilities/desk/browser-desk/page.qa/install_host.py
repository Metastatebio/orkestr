#!/usr/bin/env python3
"""Install page-qa (headless page QA helper) on the host, as root, from a `git archive` of the pin.
Actions --check, --apply and --verify; --tarball and --prefix serve offline use and tests.
Rollback: ops/page-qa/README.md ("Rollback").
"""

#   sudo env PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B ops/page-qa/install_host.py --source <archive root> --check
#   sudo env PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B ops/page-qa/install_host.py --source <archive root> --apply
#   sudo env PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B ops/page-qa/install_host.py --source <archive root> --verify
#
# --check   downloads the pinned playwright-core tarball (vendor.json), checks its npm sha512 integrity, unpacks it into a
#           scratch folder and checks its tree digest against vendor.json and the tool's own pin; checks that
#           host-tools.md is still the version this change was made against. Writes nothing on the host.
# --apply   the same, then: a copy of an existing /usr/local/libexec/orkestr-page-qa and of host-tools.md under
#           the DR page-qa folder's install-<stamp>/ (host-tools.md also next to itself as
#           .bak-pre-page-qa-<stamp>); the release dir is built beside the old one and swapped in by rename; host-tools.md
#           is replaced in place by tmp + rename (root 0444); the state and audit folders are created. Refuses while a
#           page-qa run is active.
# --verify  installed files equal the source, the vendored tree digest, the agent users can read host-tools.md, and
#           `page-qa self-test` passes (headless Chrome in a network namespace, as orkestr-executor).
# --tarball <file> uses a local copy of the npm tarball instead of downloading it (it must have the pinned integrity).
# --prefix <dir> installs below <dir> (tests; no chown, no self-test).

import argparse
import base64
import datetime
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request

INSTALL_DIR = '/usr/local/libexec/orkestr-page-qa'
HOST_TOOLS = '/var/lib/orkestr-coordinator/host-tools.md'
# main after #212: the host-tools.md this change was made against.
HOST_TOOLS_OLD = 'b18199effbd9e65dd1dd05a7316efd26e629017a6611c739992877dbdd515768'
DR = '/var/lib/orkestr-dr/page-qa-20261121'
STATE_DIRS = (('/var/lib/orkestr-page-qa', 0o711), ('/var/lib/orkestr-page-qa/runs', 0o711), ('/var/log/orkestr-page-qa', 0o700))
AGENT_USERS = ('orkestr', 'orkestr-executor')


class Stop(Exception):
    pass


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def file_sha(path):
    with open(path, 'rb') as f:
        return sha256(f.read())


def tree_digest(root):
    """sha256 over 'relpath NUL sha256 LF' sorted by relpath bytes; the same as page-qa's treeDigest."""
    lines = []
    for d, dirs, files in os.walk(root):
        for name in dirs + files:
            p = os.path.join(d, name)
            if os.path.islink(p):
                raise Stop('vendor has a symlink: %s' % os.path.relpath(p, root))
        for name in files:
            p = os.path.join(d, name)
            lines.append((os.path.relpath(p, root), file_sha(p)))
    lines.sort(key=lambda x: x[0].encode())
    h = hashlib.sha256()
    for rel, s in lines:
        h.update(rel.encode() + b'\0' + s.encode() + b'\n')
    return h.hexdigest(), len(lines)


def tool_pin(tool_text):
    """The VENDOR constants page-qa pins."""
    m = re.search(r'export const VENDOR = \{\s*name: "([^"]+)", version: "([^"]+)",\s*dir: INSTALL_DIR \+ "([^"]+)",\s*'
                  r'tree_sha256: "([0-9a-f]{64})",\s*files: (\d+),', tool_text)
    if not m:
        raise Stop('page-qa has no VENDOR pin')
    return {'name': m.group(1), 'version': m.group(2), 'subdir': m.group(3), 'tree_sha256': m.group(4), 'files': int(m.group(5))}


def fetch_tarball(vendor, local):
    if local:
        with open(local, 'rb') as f:
            data = f.read()
    else:
        with urllib.request.urlopen(vendor['tarball'], timeout=120) as r:
            data = r.read()
    got = 'sha512-' + base64.b64encode(hashlib.sha512(data).digest()).decode()
    if got != vendor['integrity']:
        raise Stop('tarball integrity mismatch')
    if vendor.get('tarball_sha256') and sha256(data) != vendor['tarball_sha256']:
        raise Stop('tarball sha256 mismatch')
    return data


def unpack(data, dest):
    """Unpack the npm tarball's package/ into dest (tarfile's data filter: no links out, no absolute paths)."""
    tmp = tempfile.mkdtemp(prefix='page-qa-vendor-')
    try:
        tgz = os.path.join(tmp, 'pkg.tgz')
        with open(tgz, 'wb') as f:
            f.write(data)
        with tarfile.open(tgz, 'r:gz') as t:
            members = t.getmembers()
            if any(not (m.name == 'package' or m.name.startswith('package/')) for m in members):
                raise Stop('tarball has entries outside package/')
            if any(not (m.isfile() or m.isdir()) for m in members):
                raise Stop('tarball has links or special files')
            t.extractall(os.path.join(tmp, 'x'), filter='data')
        shutil.move(os.path.join(tmp, 'x', 'package'), dest)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def normalise(root, chown):
    for d, dirs, files in os.walk(root):
        os.chmod(d, 0o755)
        if chown:
            os.chown(d, 0, 0)
        for name in files:
            p = os.path.join(d, name)
            os.chmod(p, 0o644)
            if chown:
                os.chown(p, 0, 0)


def running_page_qa(install_dir):
    me = str(os.getpid())
    for pid in os.listdir('/proc'):
        if not pid.isdigit() or pid == me:
            continue
        try:
            with open('/proc/%s/cmdline' % pid, 'rb') as f:
                cmd = f.read().replace(b'\0', b' ').decode(errors='replace')
        except OSError:
            continue
        if install_dir + '/page-qa' in cmd and 'install_host.py' not in cmd:
            return pid
    return None


def readable_by(user, path):
    r = subprocess.run(['/usr/sbin/runuser', '-u', user, '--', '/usr/bin/head', '-c1', path],
                       capture_output=True, timeout=30)
    return r.returncode == 0


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument('--source', required=True)
    g = ap.add_mutually_exclusive_group(required=True)
    g.add_argument('--check', action='store_true')
    g.add_argument('--apply', action='store_true')
    g.add_argument('--verify', action='store_true')
    ap.add_argument('--tarball')
    ap.add_argument('--prefix', default='')
    a = ap.parse_args(argv)
    test_mode = bool(a.prefix)
    if not test_mode and os.geteuid() != 0:
        raise Stop('run as root')
    P = lambda p: a.prefix + p  # noqa: E731
    src = os.path.abspath(a.source)
    tool_src = os.path.join(src, 'ops/page-qa/page-qa')
    host_tools_src = os.path.join(src, 'deployments/desk-login/host-tools.md')
    with open(os.path.join(src, 'ops/page-qa/vendor.json'), encoding='utf-8') as f:
        vendor = json.load(f)
    with open(tool_src, encoding='utf-8') as f:
        pin = tool_pin(f.read())
    want_sub = '/vendor/%s-%s' % (vendor['name'], vendor['version'])
    if (pin['name'], pin['version'], pin['subdir'], pin['tree_sha256'], pin['files']) != (
            vendor['name'], vendor['version'], want_sub, vendor['tree_sha256'], vendor['files']):
        raise Stop('page-qa VENDOR pin and vendor.json differ')
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    install_dir, host_tools = P(INSTALL_DIR), P(HOST_TOOLS)
    report = {'stamp': stamp, 'mode': 'check' if a.check else 'apply' if a.apply else 'verify'}

    if a.verify:
        problems = []
        if file_sha(os.path.join(install_dir, 'page-qa')) != file_sha(tool_src):
            problems.append('page-qa differs from the source')
        digest, n = tree_digest(install_dir + want_sub)
        if (digest, n) != (vendor['tree_sha256'], vendor['files']):
            problems.append('vendored tree %s (%d files)' % (digest[:12], n))
        if file_sha(host_tools) != file_sha(host_tools_src):
            problems.append('host-tools.md differs from the source')
        report.update(page_qa=file_sha(os.path.join(install_dir, 'page-qa')), vendor_tree=digest, host_tools=file_sha(host_tools))
        if not test_mode:
            for u in AGENT_USERS:
                if not readable_by(u, host_tools):
                    problems.append('%s cannot read host-tools.md' % u)
            # Under the broker's UMask=0077, as host.exec runs it; the self-test covers an unreachable ancestor and a
            # mount nested in the workspace.
            r = subprocess.run(['/bin/sh', '-c', 'umask 077; exec /usr/bin/env -i PATH=/usr/bin:/bin "$0" self-test',
                                os.path.join(install_dir, 'page-qa')], capture_output=True, text=True, timeout=118)
            try:
                st = json.loads(r.stdout.strip().splitlines()[-1])
            except (ValueError, IndexError):
                st = {'ok': False, 'error': 'no output', 'stderr': r.stderr[-300:]}
            report['self_test'] = {k: st.get(k) for k in ('ok', 'error', 'detail', 'totals', 'browser', 'viewports', 'self_test', 'ms')}
            if r.returncode != 0 or not st.get('ok'):
                problems.append('self-test failed')
            elif not (st.get('self_test') or {}).get('cover') or not (st.get('self_test') or {}).get('nested_mount'):
                problems.append('self-test did not exercise the namespace cover and nested mount')
        report['problems'] = problems
        print(json.dumps(report, indent=1))
        return 1 if problems else 0

    # check and apply: the vendored library first.
    data = fetch_tarball(vendor, a.tarball)
    stage_parent = tempfile.mkdtemp(prefix='page-qa-stage-', dir=os.path.dirname(install_dir) if a.apply else None)
    try:
        stage = os.path.join(stage_parent, 'orkestr-page-qa')
        os.makedirs(os.path.join(stage, 'vendor'))
        unpack(data, stage + want_sub)
        normalise(stage, chown=not test_mode)
        digest, n = tree_digest(stage + want_sub)
        if (digest, n) != (vendor['tree_sha256'], vendor['files']):
            raise Stop('unpacked tree %s (%d files) is not the pinned %s' % (digest, n, vendor['tree_sha256']))
        shutil.copyfile(tool_src, os.path.join(stage, 'page-qa'))
        os.chmod(os.path.join(stage, 'page-qa'), 0o755)
        os.chmod(stage, 0o755)
        if not test_mode:
            os.chown(os.path.join(stage, 'page-qa'), 0, 0)
            os.chown(stage, 0, 0)
        report.update(vendor_tree=digest, vendor_files=n, page_qa=file_sha(tool_src))
        have = file_sha(host_tools) if os.path.exists(host_tools) else None
        new = file_sha(host_tools_src)
        if have not in (HOST_TOOLS_OLD, new):
            raise Stop('%s is %s, not %s: merge by hand' % (host_tools, have, HOST_TOOLS_OLD))
        report['host_tools'] = {'installed': have, 'new': new, 'replace': have != new}
        if a.check:
            report['ok'] = True
            print(json.dumps(report, indent=1))
            return 0

        busy = running_page_qa(install_dir)
        if busy:
            raise Stop('page-qa is running (pid %s); try again when it has finished' % busy)
        bk, i = P(DR) + '/install-' + stamp, 1
        while os.path.exists(bk):
            i += 1
            bk = '%s/install-%s-%d' % (P(DR), stamp, i)
        os.makedirs(bk, mode=0o700)
        if os.path.exists(install_dir):
            shutil.copytree(install_dir, os.path.join(bk, 'orkestr-page-qa'), symlinks=True)
            report['backup_release'] = os.path.join(bk, 'orkestr-page-qa')
        old = install_dir + '.old-' + stamp
        if os.path.exists(install_dir):
            os.rename(install_dir, old)
        os.rename(stage, install_dir)
        if os.path.exists(old):
            shutil.rmtree(old)
        for d, mode in STATE_DIRS:
            os.makedirs(P(d), mode=mode, exist_ok=True)
            os.chmod(P(d), mode)
            if not test_mode:
                os.chown(P(d), 0, 0)
        if have != new:
            shutil.copy2(host_tools, host_tools + '.bak-pre-page-qa-' + stamp)
            shutil.copy2(host_tools, os.path.join(bk, 'host-tools.md'))
            tmp = host_tools + '.tmp-page-qa-' + stamp
            shutil.copyfile(host_tools_src, tmp)
            os.chmod(tmp, 0o444)
            if not test_mode:
                os.chown(tmp, 0, 0)
            os.rename(tmp, host_tools)
            report['backup_host_tools'] = host_tools + '.bak-pre-page-qa-' + stamp
        report['installed'] = {'page_qa': file_sha(os.path.join(install_dir, 'page-qa')), 'host_tools': file_sha(host_tools)}
        with open(os.path.join(bk, 'record.json'), 'w', encoding='utf-8') as f:
            json.dump(report, f, indent=1)
        report['ok'] = True
        print(json.dumps(report, indent=1))
        return 0
    finally:
        shutil.rmtree(stage_parent, ignore_errors=True)


if __name__ == '__main__':
    try:
        sys.exit(main())
    except Stop as e:
        print(json.dumps({'ok': False, 'error': str(e)}))
        sys.exit(1)
