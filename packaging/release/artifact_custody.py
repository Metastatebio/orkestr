"""Authenticate GitHub Actions uploads against a reviewed source and exact job attempt."""
import hashlib
import json
import os
from pathlib import PurePosixPath
import re
import shutil
import stat
import subprocess
from urllib.request import Request, urlopen
from zipfile import ZipFile

SHA256 = r'[0-9a-f]{64}'
UPLOADER = '##[group]Run actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02'


def require(condition, message):
    if not condition:
        raise ValueError(message)


def git(repo, *args):
    return subprocess.check_output(['git', '--no-replace-objects', '-C', repo, *args],
                                   stderr=subprocess.DEVNULL)


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def json_bytes(record):
    return (json.dumps(record, sort_keys=True, separators=(',', ':')) + '\n').encode()


def request(repo, endpoint, target=None):
    require(re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', repo), 'invalid repository')
    req = Request(f'https://api.github.com/repos/{repo}/actions/{endpoint}',
                  headers={'Accept': 'application/vnd.github+json', 'User-Agent': 'orkestr-release-custody'})
    # urllib drops unredirected headers when following redirects to artifact storage.
    if token := os.environ.get('GH_TOKEN'):
        req.add_unredirected_header('Authorization', f'Bearer {token}')
    with urlopen(req, timeout=60) as response:
        if target is None:
            return response.read()
        with target.open('xb') as stream:
            shutil.copyfileobj(response, stream)


def read_api(repo, endpoint):
    return json.loads(request(repo, endpoint))


def upload_evidence(log, name):
    """Match the pinned upload-artifact action's digest and finalization within one step."""
    digest_value = None
    uploads = []
    upload_step = selected = running = False
    for line in log.decode().splitlines():
        # GitHub prefixes every line with a timestamp and can add ANSI styling.
        line = re.sub(r'\x1b\[[0-9;]*m', '', line).partition(' ')[2]
        if line.startswith('##[group]'):
            selected, running, digest_value = False, False, None
            upload_step = line == UPLOADER
        elif upload_step and line == f'  name: {name}':
            selected = True
        elif line == '##[endgroup]':
            running, upload_step = selected, False
        if not running:
            continue
        match = re.fullmatch(r'SHA256 digest of uploaded artifact zip is (' + SHA256 + ')', line)
        if match:
            digest_value = match[1]
        match = re.fullmatch(r'Artifact ' + re.escape(name) + r'\.zip successfully finalized\. Artifact ID ([1-9][0-9]*)',
                             line)
        if match:
            uploads.append((int(match[1]), digest_value))
            digest_value = None
    require(len(uploads) == 1 and uploads[0][1] is not None, 'missing or ambiguous job upload evidence')
    return uploads[0]


def verify_job(repo, checkout, policy):
    repository_id = policy['repository_id']
    head, branch = policy['head'], policy['branch']
    workflow_path, workflow_hash = policy['workflow_path'], policy['workflow_sha256']
    run_id, attempt = policy['run_id'], policy['run_attempt']
    require(re.fullmatch(r'[a-zA-Z0-9/_-]+', branch)
            and re.fullmatch(r'[0-9a-f]{40}', head)
            and re.fullmatch(r'\.github/workflows/[A-Za-z0-9_.-]+\.ya?ml', workflow_path)
            and all(type(value) is int and value > 0 for value in (repository_id, run_id, attempt)),
            'invalid reviewed producer policy')
    require(head.encode() in git(checkout, 'rev-list', '--first-parent', f'refs/remotes/origin/{branch}').splitlines(),
            'producer head is outside the protected branch first-parent history')
    require(hashlib.sha256(git(checkout, 'show', f'{head}:{workflow_path}')).hexdigest() == workflow_hash,
            'reviewed workflow hash mismatch')
    run_path = f'runs/{run_id}/attempts/{attempt}'
    run = read_api(repo, run_path)
    require((run['id'], run['run_attempt'], run['workflow_id'], run['path'], run['event'], run['head_branch'],
             run['head_sha'], run['repository']['id'], run['head_repository']['id'], run['conclusion'])
            == (run_id, attempt, policy['workflow_id'], workflow_path, policy['event'], policy['run_branch'],
                head, repository_id, repository_id, 'success'), 'reviewed run identity or conclusion mismatch')
    jobs = read_api(repo, run_path + '/jobs?per_page=100')['jobs']
    matched = [job for job in jobs if job['name'] == policy['job']]
    require(len(matched) == 1, 'producer job is missing or ambiguous')
    job = matched[0]
    require(job['run_id'] == run_id and job['head_sha'] == head and job['conclusion'] == 'success'
            and job['status'] == 'completed' and job['run_attempt'] == attempt
            and job['id'] == policy['job_id'], 'reviewed producer job mismatch')
    return request(repo, f"jobs/{job['id']}/logs")


def download(repo, policy, log, artifact, target):
    artifact_id, sha256 = upload_evidence(log, artifact['name'])
    require((artifact_id, sha256) == (artifact['id'], artifact['sha256']), 'reviewed artifact pin mismatch')
    meta = read_api(repo, f'artifacts/{artifact_id}')
    require(meta['id'] == artifact_id and meta['name'] == artifact['name'] and not meta['expired']
            and meta['digest'] == f'sha256:{sha256}'
            and (meta['workflow_run']['id'], meta['workflow_run']['head_sha'],
                 meta['workflow_run']['repository_id'], meta['workflow_run']['head_repository_id'])
            == (policy['run_id'], policy['head'], policy['repository_id'], policy['repository_id']),
            'artifact metadata mismatch')
    request(repo, f'artifacts/{artifact_id}/zip', target)
    require(digest(target) == sha256, 'downloaded archive digest mismatch')
    return {'run_id': policy['run_id'], 'run_attempt': policy['run_attempt'], 'job_id': policy['job_id'],
            'conclusion': 'success', 'artifact_id': artifact_id, 'artifact_sha256': sha256}


def unpack(archive, target):
    target.mkdir()
    with ZipFile(archive) as bundle:
        seen = set()
        for member in bundle.infolist():
            name = PurePosixPath(member.filename)
            kind = stat.S_IFMT(member.external_attr >> 16)
            require(name.parts and not name.is_absolute() and '..' not in name.parts and name not in seen
                    and kind in (0, stat.S_IFREG, stat.S_IFDIR)
                    and (kind == 0 or member.is_dir() == (kind == stat.S_IFDIR)), 'unexpected artifact member')
            seen.add(name)
            path = target / name
            if member.is_dir():
                path.mkdir(parents=True, exist_ok=True)
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                with bundle.open(member) as source, path.open('xb') as dest:
                    shutil.copyfileobj(source, dest)
