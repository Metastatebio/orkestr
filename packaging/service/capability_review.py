"""ADR 0003 tier classification and approval evidence for Debian intake."""

from functools import cache
import json
import os
import re
from urllib.request import urlopen

import deb

REPOSITORY = 'Metastatebio/orkestr'
TIERS = ('T0', 'T1', 'T2')
T1_PERMISSIONS = {
    ('net', 'egress'), ('credential', 'read'), ('chat', 'read'),
    ('alert', 'emit'), ('event', 'subscribe'), ('core', 'read'),
}
CURRENT_CHAT_READ = 'chat:read:current'
SCOPED_CORE_EFFECTS = {
    ('orkestr.app-links', 'host_tool'): {'core:write:app-links'},
    ('platform.deadline-continuation', 'watcher'): {'core:write:deadline-continuation'},
}


def proposal_binding(receipt_sha256: str, proposing_chat: str) -> str:
    return deb.sha(f'{receipt_sha256}\n{proposing_chat}'.encode())


def required_tier(manifest: dict, receipt_sha256: str, trusted_proposals: set[str]) -> int:
    permissions = set(manifest['permissions'])
    # The release gate has no inventory of pre-existing secret grants. Unknown
    # permission classes and secret declarations require direct owner approval.
    core_effects = SCOPED_CORE_EFFECTS.get((manifest['id'], manifest['kind']), set())
    if manifest['secrets'] or any(tuple(permission.split(':')[:2]) not in T1_PERMISSIONS
                                  for permission in permissions - core_effects):
        return 2
    chats = manifest['grants']['chats']
    chat_local = (permissions <= {CURRENT_CHAT_READ}
                  and len(chats) == 1
                  and proposal_binding(receipt_sha256, chats[0]) in trusted_proposals
                  and manifest['alert_route']['default'] == 'info')
    if manifest['kind'] in {'skill', 'watcher'} and chat_local:
        return 0
    return 1


def github(path: str) -> tuple[object, bool]:
    with urlopen(f'https://api.github.com/repos/{REPOSITORY}/{path}', timeout=15) as result:
        return json.load(result), 'rel="next"' in result.headers.get('Link', '')


@cache
def pull_request_reviews(number: int) -> tuple[dict, list[dict]]:
    pull, _ = github(f'pulls/{number}')
    reviews = []
    for page in range(1, 11):
        entries, more = github(f'pulls/{number}/reviews?per_page=100&page={page}')
        reviews.extend(entries)
        if not more:
            return pull, reviews
    raise deb.Rejected('too many pull request reviews')


def approval_commit(reference: str, source: str) -> str:
    matched = re.fullmatch(r'github-pr:([1-9][0-9]{0,9})', reference)
    deb.require(matched, 'expected a GitHub pull request review reference')
    coordinators = set(os.environ.get('ORKESTR_CAPABILITY_COORDINATOR_IDS', '').split())
    independent = set(os.environ.get('ORKESTR_CAPABILITY_REVIEWER_IDS', '').split())
    deb.require(coordinators and independent and not coordinators & independent,
                'capability reviewer roles are unconfigured or overlap')
    pull, reviews = pull_request_reviews(int(matched[1]))
    head = pull['head']['sha']
    merge_group = (os.environ.get('GITHUB_EVENT_NAME') == 'merge_group'
                   and os.environ.get('GITHUB_REPOSITORY') == REPOSITORY
                   and os.environ.get('GITHUB_SHA') == source)
    deb.require(pull['base']['repo']['full_name'].casefold() == REPOSITORY.casefold()
                and pull['base']['ref'] == 'integration' and re.fullmatch(r'[0-9a-f]{40}', head)
                and (pull['merged'] is True or (pull['state'] == 'open' and (head == source or merge_group))),
                'expected a merged integration pull request, exact open candidate or merge group')
    author = pull['user']['id']
    latest = {str(review['user']['id']): review for review in reviews
              if review.get('user') and review['user']['id'] != author
              and review['state'] in {'APPROVED', 'CHANGES_REQUESTED', 'DISMISSED'}}
    approved = {user for user, review in latest.items()
                if review['state'] == 'APPROVED' and review['commit_id'] == head}
    deb.require(approved & coordinators and approved & independent,
                'expected coordinator and independent approvals on the exact pull request head')
    return head
