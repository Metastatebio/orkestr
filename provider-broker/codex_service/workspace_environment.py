"""Closed shape of the environment named in a project folder's settings."""
import re

from .contract import require


def key(value):
    return type(value) is str and re.fullmatch('[A-Za-z_][A-Za-z0-9_]{0,127}', value) is not None and \
        not value.startswith(('LD_', 'PYTHON', 'ORKESTR_', 'CODEX_', 'CLAUDE_')) and value not in \
        ('BASH_ENV', 'ENV', 'IFS', 'SHELLOPTS', 'BASHOPTS')


def definition(value):
    require(type(value) is dict and {'environment'} <= set(value) <= {'environment', 'credentials'},
            'managed_workspace_environment_fields')
    environment = value['environment']
    require(type(environment) is dict and {'HOME', 'PATH'} <= set(environment) and len(environment) <= 128 and
            all(key(k) and type(v) is str and '\0' not in v and len(v) <= 16384
                for k, v in environment.items()) and environment['HOME'].startswith('/') and
            environment['HOME'] != '/' and all(p not in ('', '.', '..') for p in environment['HOME'].split('/')[1:])
            and 'PWD' not in environment, 'managed_workspace_environment')
    files = value.get('credentials', [])
    require(type(files) is list and len(files) <= 8, 'managed_workspace_credentials')
    names = set(environment)
    paths = set()
    for selected in files:
        require(type(selected) is dict and set(selected) == {'path', 'keys'}, 'managed_workspace_credential_fields')
        path, keys = selected['path'], selected['keys']
        require(type(path) is str and path.startswith('/') and 1 < len(path) <= 4096 and '\0' not in path and
                all(p not in ('', '.', '..') for p in path.split('/')[1:]) and path not in paths,
                'managed_workspace_credential_path')
        require(type(keys) is list and 0 < len(keys) <= 64 and all(key(k) and k not in ('HOME', 'PATH', 'PWD')
                and k not in names for k in keys) and len(set(keys)) == len(keys), 'managed_workspace_credential_keys')
        names.update(keys); paths.add(path)
    require(len(names) <= 256, 'managed_workspace_environment_bound')
    return value
