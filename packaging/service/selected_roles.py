"""Prepare the fixed Fast profile without invoking any executable."""
from closure import pin, require

NAMES = ("fast",)


def entries(value):
    # A plan may still name the places of the removed workers; the package does not.
    require(type(value) is dict and set(value) - {"workers"} == set(NAMES), 'closed role plan required')
    return [(role, value[role]) for role in NAMES]


def validate(value, trust, uid, roots, preserve):
    result = {}
    for role, item in entries(value):
        require(type(item) is dict and set(item) == {'workspace', 'state_root'}, 'closed role paths required')
        workspace = trust.private(item['workspace'], uid, True)
        state = trust.private(item['state_root'], uid, True)
        for other in [roots[0], roots[1], *roots[3:]]:
            require(workspace != other and workspace not in other.parents and other not in workspace.parents,
                    'isolated role workspace overlap')
        require(preserve or not any(state.iterdir()), 'fresh role native state required')
        result[role] = (workspace, state)
    states = [state for _, state in result.values()]
    workspaces = [workspace for workspace, _ in result.values()]
    for index, state in enumerate(states):
        for other in [*states[index + 1:], *roots, *workspaces]:
            require(state != other and state not in other.parents and other not in state.parents,
                    'isolated role state overlap')
    return result


def emit(inner, paths, profile, gid, entry, write, encoded):
    roles = {}
    for role in NAMES:
        workspace, state = paths[role]
        launcher = inner / f'launcher-{role}.py'
        write(launcher, entry(inner, 'broker-' + role), gid, True)
        write(inner / f'profile-{role}.json', encoded({**profile,
              'workspace': str(workspace), 'state_root': str(state)}), gid)
        roles[role] = {'launcher': str(launcher), 'launcher_sha256': pin(launcher)['sha256'],
                 'workspace': str(workspace)}
    return roles
