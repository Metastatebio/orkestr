#!/usr/bin/env python3
"""HTTP and CLI contract probes for the switch away from the older public app, UI and CLI.

  v1_surface_probe.py --manifest PATH [--base-url URL] [--cli PATH] [--check-upstream]
                      [--only http|cli] [--timeout SECONDS]

The manifest is JSON with two lists:

  "http": [{"id", "host", "method", "path", "expect": {"status": [..],
            "json": {key: value}, "header": {name: value}, "upstream": NAME}}]
  "cli":  [{"id", "argv": [..], "stdin": TEXT, "expect": {"exit": N,
            "code": CODE, "stdout_json": {key: value}}}]

HTTP probes go to --base-url (a loopback edge, for example a staged Caddy on a
spare port) with the probe's Host header, so one edge answers for every site.
Redirects are not followed. Every HTTP probe must name the statuses it
accepts, so it asserts something on a real edge too. `upstream` is checked
only with --check-upstream, against the `X-Probe-Upstream` header that the
stand-in upstreams of a staged test set; a real edge never sends it. CLI probes run --cli with the probe's
argv and compare the exit code and the `code` field of the one JSON line on
stderr. Each CLI probe must specify an expected exit code. Output is one JSON
object per probe on stdout and a summary on stderr. Exit 1 when a probe fails,
or 2 for an invalid manifest or an empty selection. No probe sends credentials.
"""
import argparse
import http.client
import json
import subprocess
import sys
from urllib import parse

UPSTREAM_HEADER = 'X-Probe-Upstream'


def load_manifest(path):
    with open(path, encoding='utf-8') as handle:
        manifest = json.load(handle)
    ids = [p['id'] for p in manifest.get('http', []) + manifest.get('cli', [])]
    if len(ids) != len(set(ids)):
        raise ValueError('duplicate probe id')
    # A probe that only names an upstream would assert nothing on a real edge.
    unasserted = [p['id'] for p in manifest.get('http', []) if not p.get('expect', {}).get('status')]
    if unasserted:
        raise ValueError(f'http probes without a status expectation: {", ".join(unasserted)}')
    unasserted = [p['id'] for p in manifest.get('cli', []) if type(p.get('expect', {}).get('exit')) is not int]
    if unasserted:
        raise ValueError(f'cli probes without an integer exit expectation: {", ".join(unasserted)}')
    return manifest


def subset(expected, actual):
    """Keys of `expected` that differ in `actual` (dict values compare recursively)."""
    if not isinstance(actual, dict):
        return sorted(expected)
    wrong = []
    for key, value in expected.items():
        if isinstance(value, dict):
            wrong += [f'{key}.{k}' for k in subset(value, actual.get(key))]
        elif actual.get(key) != value:
            wrong.append(key)
    return wrong


def probe_http(base_url, probe, timeout=10, check_upstream=False):
    parsed = parse.urlsplit(base_url)
    conn_cls = http.client.HTTPSConnection if parsed.scheme == 'https' else http.client.HTTPConnection
    conn = conn_cls(parsed.hostname, parsed.port, timeout=timeout)
    expect = probe.get('expect', {})
    result = {'id': probe['id'], 'kind': 'http', 'ok': False}
    try:
        conn.request(probe.get('method', 'GET'), probe['path'], headers={'Host': probe['host'], 'Accept': '*/*'})
        response = conn.getresponse()
        raw = response.read(65536)
        headers = {k.lower(): v for k, v in response.getheaders()}
    except (OSError, http.client.HTTPException) as failure:
        result['error'] = type(failure).__name__
        return result
    finally:
        conn.close()
    result['status'] = response.status
    problems = []
    if 'status' in expect and response.status not in expect['status']:
        problems.append('status')
    if 'json' in expect:
        try:
            body = json.loads(raw)
        except ValueError:
            body = None
        problems += [f'json.{k}' for k in subset(expect['json'], body)]
    for name, value in expect.get('header', {}).items():
        if headers.get(name.lower()) != value:
            problems.append(f'header.{name}')
    if check_upstream and 'upstream' in expect:
        result['upstream'] = headers.get(UPSTREAM_HEADER.lower())
        if result['upstream'] != expect['upstream']:
            problems.append('upstream')
    result['ok'] = not problems
    if problems:
        result['problems'] = problems
    return result


def probe_cli(cli, probe, timeout=30, runner=subprocess.run):
    expect = probe.get('expect', {})
    command = [cli, *probe['argv']] if isinstance(cli, str) else [*cli, *probe['argv']]
    result = {'id': probe['id'], 'kind': 'cli', 'ok': False}
    try:
        done = runner(command, input=probe.get('stdin', ''), capture_output=True, text=True, timeout=timeout)
    except (OSError, subprocess.TimeoutExpired) as failure:
        result['error'] = type(failure).__name__
        return result
    result['exit'] = done.returncode
    problems = []
    if 'exit' in expect and done.returncode != expect['exit']:
        problems.append('exit')
    if 'code' in expect:
        code = None
        for line in reversed(done.stderr.strip().splitlines()):
            try:
                code = json.loads(line).get('code')
                break
            except (ValueError, AttributeError):
                continue
        result['code'] = code
        if code != expect['code']:
            problems.append('code')
    if 'stdout_json' in expect:
        try:
            body = json.loads(done.stdout)
        except ValueError:
            body = None
        problems += [f'stdout.{k}' for k in subset(expect['stdout_json'], body)]
    result['ok'] = not problems
    if problems:
        result['problems'] = problems
    return result


def run(manifest, base_url=None, cli=None, only=None, timeout=10, check_upstream=False, runner=subprocess.run):
    results = []
    if only in (None, 'http'):
        if manifest.get('http') and not base_url:
            raise ValueError('--base-url is required for http probes')
        results += [probe_http(base_url, p, timeout, check_upstream) for p in manifest.get('http', [])]
    if only in (None, 'cli'):
        if manifest.get('cli') and not cli:
            raise ValueError('--cli is required for cli probes')
        results += [probe_cli(cli, p, timeout, runner) for p in manifest.get('cli', [])]
    if not results:
        selected = f'{only} ' if only else ''
        raise ValueError(f'no {selected}probes selected')
    return results


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
                                     allow_abbrev=False)
    parser.add_argument('--manifest', required=True)
    parser.add_argument('--base-url')
    parser.add_argument('--cli', help='CLI executable; for a Python file pass "python3 -I -S -B PATH" via --cli-python')
    parser.add_argument('--cli-python', help='run this Python file as the CLI with python3 -I -S -B')
    parser.add_argument('--only', choices=['http', 'cli'])
    parser.add_argument('--timeout', type=float, default=10)
    parser.add_argument('--check-upstream', action='store_true')
    args = parser.parse_args(argv)
    cli = [sys.executable, '-I', '-S', '-B', args.cli_python] if args.cli_python else args.cli
    try:
        results = run(load_manifest(args.manifest), args.base_url, cli, args.only, args.timeout, args.check_upstream)
    except (OSError, ValueError, KeyError) as failure:
        print(json.dumps({'ok': False, 'error': str(failure)[:200]}), file=sys.stderr)
        return 2
    for result in results:
        print(json.dumps(result, sort_keys=True))
    failed = [r['id'] for r in results if not r['ok']]
    print(json.dumps({'probes': len(results), 'failed': failed}), file=sys.stderr)
    return 1 if failed else 0


if __name__ == '__main__':
    sys.exit(main())
