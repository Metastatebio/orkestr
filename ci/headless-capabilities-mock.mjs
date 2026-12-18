// Synthetic scoped capability views for the CI browser tests (ORK-921 W1-03):
// the server's `/api/v2/conversations/{id}/capabilities/view` answer per chat.
// Each chat lists only what it holds a grant for; the labels are the words
// the server authors (crates/contracts capability/view.rs).
const A = '00000000-0000-4000-8000-00000000000a';
const B = '00000000-0000-4000-8000-00000000000b';

const view = (id, version, kind, lifecycle, health, run, extra = {}) => ({
  id, version, owner: 'thread:sample-maintainer', kind, lifecycle, health,
  last_run_at_ms: run === null ? null : Date.now() - run,
  kind_label: { skill: 'Skill', watcher: 'Watcher', hook: 'Hook', host_tool: 'Host tool' }[kind],
  lifecycle_label: { active: 'Active', disabled: 'Disabled' }[lifecycle],
  health_label: { not_required: 'No health check', healthy: 'Healthy', failed: 'Failing' }[health],
  last_run_label: run === null ? 'Never run' : `Ran ${Math.round(run / 60_000)} min ago`,
  grant: { granted_here: true, other_chats: 0, label: 'Granted to this chat' },
  alert: null,
  ...extra,
});

export function capabilityViews() {
  return {
    [A]: [
      view('example.guide', '1.0.0', 'skill', 'active', 'not_required', null),
      view('example.watcher', '1.2.0', 'watcher', 'active', 'failed', 15 * 60_000,
        { alert: { case_id: '#C-901', label: 'alert case #C-901' } }),
      view('example.hook', '1.0.0', 'hook', 'active', 'healthy', 2 * 60_000),
      view('example.host_tool', '2.0.0', 'host_tool', 'disabled', 'healthy', 5 * 60_000),
    ],
    [B]: [view('example.only_b', '3.1.0', 'skill', 'active', 'not_required', null)],
  };
}

export async function capabilitiesApi(state, req, res, url, { json }) {
  const match = /^\/api\/v2\/conversations\/([0-9a-f-]{36})\/capabilities\/view$/.exec(url.pathname);
  if (!match) return false;
  if (req.method !== 'GET') {
    json(res, 405, { code: 'method_not_allowed', message: 'Method not allowed' });
    return true;
  }
  state.capabilityReads = (state.capabilityReads ?? 0) + 1;
  json(res, 200, { capabilities: (state.capabilityViews ??= capabilityViews())[match[1]] ?? [], next_after: null });
  return true;
}
