"""Closed HTTP beta configuration grammar pinned to Runtime 1b2dc432b.

Shape validation grants no workspace, launcher, manager-peer or provider authority.
"""
import json
from pathlib import Path
import re
import uuid

from closure import require

FIELDS = {'schema_version', 'owner_id', 'conversation_id', 'manager_socket',
          'launcher', 'launcher_sha256', 'workspace', 'namespace', 'supervisor_key'}


# Room for many per-conversation command profiles (each conversation with its
# own workspace); the server, packager and manager share these bounds.
MAX_BETA_CONFIG_BYTES = 262144


def codex_default_model(value):
    """Optional Codex model for Deep and Worker turns of chats without one
    (Core's `codex_default_valid`): a launch model, never Claude or Fable."""
    if 'codex_default_model' not in value:
        return
    model = value['codex_default_model']
    require(type(model) is str and 0 < len(model) <= 120 and not model.isdigit()
            and all(c.isascii() and (c.isalnum() or c in '._:-') for c in model)
            and model.lower() not in ('openai', 'azure', 'openrouter')
            and not model.lower().startswith('claude')
            and 'fable' not in re.split('[^a-z0-9]', model.lower()),
            'Codex default model required')


def provider_routing(value):
    """Generic operator vocabulary; never a model-supplied runtime setting."""
    if 'provider_routing' not in value:
        return
    policy = value['provider_routing']
    require(type(policy) is dict and set(policy) - {'allow_native_handoff'} == {'rules'}
            and type(policy.get('allow_native_handoff', False)) is bool,
            'closed provider routing policy required')
    rules = policy['rules']
    require(type(rules) is list and 1 <= len(rules) <= 32, 'bounded provider routing rules required')
    ids = set()
    for rule in rules:
        require(type(rule) is dict and set(rule) - {'conversations', 'terms'} ==
                {'id', 'threshold', 'excluded', 'preferred'}, 'closed provider routing rule required')
        key = rule['id']
        require(type(key) is str and re.fullmatch(r'[A-Za-z0-9_.-]{1,64}', key)
                and key not in ids, 'unique routing rule identifier required')
        ids.add(key)
        require(rule['excluded'] in ('codex', 'claude') and rule['preferred'] in ('codex', 'claude')
                and rule['excluded'] != rule['preferred'], 'distinct routing providers required')
        require(type(rule['threshold']) is int and 1 <= rule['threshold'] <= 1024, 'bounded routing threshold required')
        conversations, terms = rule.get('conversations', []), rule.get('terms', [])
        require(type(conversations) is list and len(conversations) <= 128
                and type(terms) is list and len(terms) <= 256 and (conversations or terms),
                'bounded routing scope required')
        for conversation in conversations:
            try:
                parsed = uuid.UUID(conversation)
            except (ValueError, TypeError, AttributeError):
                require(False, 'canonical routing conversation required')
            require(str(parsed) == conversation and parsed.int != 0, 'canonical routing conversation required')
        for term in terms:
            require(type(term) is dict and set(term) == {'text', 'weight'}, 'closed routing term required')
            text = term['text']
            require(type(text) is str and text.strip() and len(text.encode()) <= 128
                    and not any(ord(c) < 32 or ord(c) == 127 for c in text), 'bounded routing term required')
            require(type(term['weight']) is int and 1 <= term['weight'] <= 1024, 'bounded routing weight required')

def absolute(path):
    return (type(path) is str and 0 < len(path.encode()) <= 4096 and '\x00' not in path and
            Path(path).is_absolute() and Path(path) != Path('/') and '..' not in Path(path).parts)


def host_full_access(value):
    """Instance-level V1-equivalent access (equivalent to host root). Shape only."""
    require(type(value) is dict and set(value) <= {'providers', 'environment', 'environment_files'} and
            type(value.get('providers', True)) is bool, 'closed host full access required')
    # Private env files (paths only; never opened by the packager): the host
    # provider sources them at launch, so their values never enter argv,
    # plans or packages.
    files = value.get('environment_files', [])
    require(type(files) is list and len(files) <= 8 and len(set(files)) == len(files) and
            all(type(f) is str and absolute(f) and '\x00' not in f for f in files),
            'host full access environment files required')
    environment = value.get('environment')
    require(type(environment) is dict and {'HOME', 'PATH'} <= set(environment) and
            len(environment) <= 256 and all(
                type(k) is str and re.fullmatch(r'[A-Za-z_][A-Za-z0-9_]{0,127}', k) and
                type(v) is str and '\x00' not in v for k, v in environment.items()) and
            absolute(environment['HOME']), 'host full access environment required')
    return value


def unique(pairs):
    value = {}
    for key, item in pairs:
        require(key not in value, 'duplicate beta config field')
        value[key] = item
    return value


def validate(raw):
    require(type(raw) is bytes and len(raw) <= MAX_BETA_CONFIG_BYTES, 'bounded beta config required')
    value = json.loads(raw.decode('utf-8'), object_pairs_hook=unique,
                       parse_constant=lambda _: (_ for _ in ()).throw(RuntimeError('invalid beta number')))
    require(type(value) is dict and set(value) - {'roles', 'max_active_windows', 'host_full_access', 'claude', 'window_max_minutes', 'conversation_window_max_minutes', 'conversation_workspaces', 'provider_routing', 'codex_default_model', 'identity_split', 'managed_host', 'deploy_maintenance_marker', 'release_interruption_dir', 'native_attach_dir'} == FIELDS, 'closed beta config fields required')
    require(type(value['schema_version']) is int and value['schema_version'] == 1, 'beta schema version')
    for name in ('owner_id', 'conversation_id'):
        text = value[name]
        require(type(text) is str, 'beta UUID required')
        try:
            identifier = uuid.UUID(text)
        except ValueError:
            raise RuntimeError('beta UUID required') from None
        require(identifier.int != 0, 'nonnil beta UUID required')
    for name in ('manager_socket', 'launcher', 'workspace'):
        text = value[name]
        require(type(text) is str and '\x00' not in text and Path(text).is_absolute(), 'absolute beta path required')
    for name in ('namespace', 'supervisor_key'):
        require(type(value[name]) is str and re.fullmatch(r'[A-Za-z0-9_.:-]{1,128}', value[name]), 'bounded beta identifier required')
    require(type(value['launcher_sha256']) is str and re.fullmatch('[0-9a-f]{64}', value['launcher_sha256']), 'beta launcher digest required')
    if 'deploy_maintenance_marker' in value:
        marker=value['deploy_maintenance_marker']
        require(absolute(marker) and not marker.endswith('/')
                and all(part not in ('','.','..') for part in marker.split('/')[1:]),
                'normalized deploy maintenance marker required')
    if 'release_interruption_dir' in value:
        directory=value['release_interruption_dir']
        require(absolute(directory) and not directory.endswith('/')
                and all(part not in ('','.','..') for part in directory.split('/')[1:]),
                'normalized release interruption directory required')
    if 'native_attach_dir' in value:
        directory=value['native_attach_dir']
        require(absolute(directory) and not directory.endswith('/')
                and all(part not in ('','.','..') for part in directory.split('/')[1:]),
                'normalized native attach directory required')
    if 'identity_split' in value:
        identity=value['identity_split']
        require(type(identity) is dict and set(identity)=={'authority_uid','executor_uid','shared_gid'}
                and all(type(identity[k]) is int and 0<identity[k]<2**31 for k in identity)
                and identity['authority_uid']!=identity['executor_uid'],'closed split service identity required')
        require('host_full_access' not in value,'split legacy privileged mode refused')
    if 'roles' in value:
        roles=value['roles']
        require(type(roles) is dict and set(roles)=={'fast'},'closed beta roles required')
        for role in roles.values():
            require(type(role) is dict and set(role)=={'launcher','launcher_sha256','workspace'},
                    'closed beta role fields required')
            for key in ('launcher','workspace'):
                require(type(role[key]) is str and '\x00' not in role[key] and Path(role[key]).is_absolute(),
                        'absolute beta role path required')
            require(type(role['launcher_sha256']) is str and re.fullmatch('[0-9a-f]{64}',role['launcher_sha256']),
                    'beta role launcher digest required')
            require(role['launcher']!=value['launcher'],'distinct beta role launchers required')
    if 'max_active_windows' in value:
        capacity = value['max_active_windows']
        require(type(capacity) is int and 1 <= capacity <= 12, 'bounded beta window capacity required')
    window_lifetimes(value)
    conversation_workspaces(value)
    provider_routing(value)
    codex_default_model(value)
    if 'managed_host' in value:
        require('identity_split' in value and 'host_full_access' not in value,
                'managed host requires identity split and excludes legacy full access')
        host_full_access(value['managed_host'])
        require(value['managed_host'].get('providers', True) is True, 'managed host requires host providers')
    if 'host_full_access' in value:
        host_full_access(value['host_full_access'])
    if 'claude' in value:
        selected = value['claude']
        require(type(selected) is dict and set(selected) - {'fast'} == {'launcher', 'launcher_sha256', 'workspace', 'default'}
                and all(absolute(selected[k]) for k in ('launcher', 'workspace'))
                and type(selected['launcher_sha256']) is str and re.fullmatch('[0-9a-f]{64}', selected['launcher_sha256'])
                and type(selected['default']) is bool and type(selected.get('fast', False)) is bool
                and selected['launcher'] != value['launcher'] and ('host_full_access' in value or 'identity_split' in value),
                'closed Claude window configuration requires host_full_access')
    return value


def window_lifetimes(value):
    """Optional window lifetime ceilings (minutes, 15..240), instance-wide and
    per conversation. Runtime extends a working window only up to these."""
    if 'window_max_minutes' in value:
        minutes = value['window_max_minutes']
        require(type(minutes) is int and 15 <= minutes <= 240, 'window lifetime ceiling')
    if 'conversation_window_max_minutes' in value:
        table = value['conversation_window_max_minutes']
        require(type(table) is dict and len(table) <= 64, 'window lifetime ceilings')
        for conversation, minutes in table.items():
            try:
                identifier = uuid.UUID(conversation)
            except (ValueError, TypeError, AttributeError):
                raise RuntimeError('window lifetime conversation') from None
            require(str(identifier) == conversation and identifier.int != 0
                    and type(minutes) is int and 15 <= minutes <= 240, 'window lifetime ceilings')
    return value


def conversation_workspaces(value):
    """Optional per-conversation Codex and Claude Deep/Fast working directories (for a
    migrated V1 thread's workspace). Host full access only."""
    if 'conversation_workspaces' not in value:
        return value
    table = value['conversation_workspaces']
    require(type(table) is dict and 0 < len(table) <= 128 and ('host_full_access' in value or 'managed_host' in value),
            'conversation workspaces require an explicit host profile')
    for conversation, path in table.items():
        try:
            identifier = uuid.UUID(conversation)
        except (ValueError, TypeError, AttributeError):
            raise RuntimeError('conversation workspace conversation') from None
        if type(path) is dict:
            require(set(path) == {'path', 'shared'} and path['shared'] is True,
                    'explicit shared conversation workspace required')
            path = path['path']
        require(str(identifier) == conversation and identifier.int != 0
                and type(path) is str and path.startswith('/') and path != '/' and '\x00' not in path
                and not path.endswith('/') and len(path) <= 4096
                and all(part not in ('', '.', '..') for part in path.split('/')[1:]),
                'conversation workspace path')
    return value
