"""Goal commands and snapshot output for the installed ledger tool."""
import argparse
import json

ACTIONS = ('goals-on', 'goal-update', 'goal-propose', 'goal-event')

INSTRUCTIONS = """
Goals
- Every chat with real work has one to three goals. Each says what is reached (--target, for example "50 per week") by its last day (--due YYYY-MM-DD). Take both from what the owner already said and record them yourself, without a question or an approval. When he changes a goal in any words, change it at once. A target or date of a recorded goal needs --expected-revision from snapshot. On a conflict read the goal again; a newer change by the owner stays. Leave out a target or date he never said; Core lists a goal without a date for him.
- A new goal needs a new UUID, --title and --status active. A fourth open goal is refused: finish or merge one. A chat for tests or notices needs no goal.
- Give every new task its goal with task-set-goal, and link or close every open task without one.
- Core works on the active goals of a chat with its timer "Work on goals", once a day. When the owner wants another rhythm, change that timer with agent_timer.py upsert and the same label. A goal whose --next-check date (work-fields) has not come is passed over; clear the date when the wait ends earlier.
- Blockers of all goals are in the owner's list. In each session record the whole list again with goal-update --blockers '[{{"text": "Offer is missing", "owner": "person:Supplier"}}]'; that is the check, and a list nobody checks for a week leaves the owner's view. The owner is who must act: owner, chat:NAME, person:NAME or machine:NAME. Core keeps since when. Turn an old plain text into this form or drop it. If one is on the owner, ask him once with a question; his answer clears it.
- Use goals-on only when the owner asked for goals, for this chat or for all chats, and give it the Core message id of that request. If he switched goals off in this chat, only a new request from him about goals counts; any other later message does not, even though Core accepts its id. Without such a request goals stay off.
- Reuse relevant recorded goals. Preserve the owner's accepted objective and done condition. Use goal-update for changed progress, specific blockers and next recommendation, and goal-propose for a proposed objective change. Reuse an existing pending decision.
- goal-event records a verified run or tool outcome; it does not prove the goal is complete. Keep routine checks internal and distinguish useful output or learning from a measured goal outcome.
- Record a gate only for a specific action. With work-fields --gates, give blocked_action and the specific failed_action or owner_policy. Keep the rest of the goal moving.
"""

HINTS = {
    'ledger_goals_disabled': 'Goals are off for this conversation.',
    'ledger_goals_off_by_owner': 'The owner switched goals off after that message. They stay off until he asks again.',
    'ledger_goal_owner_authored': 'The owner sets the title, objective and status. Update the target, date, progress, blockers or the next step.',
    'ledger_goal_paused': 'The goal is paused. Record progress without changing its status.',
    'ledger_goal_invalid_as_of': 'Use a current observation time for changed facts.',
    'ledger_goal_decision_pending': 'The owner already has an open decision for this goal.',
    'ledger_goal_run_result_unverified': 'Core has no matching terminal run result in this conversation.',
    'ledger_goal_tool_run_mismatch': 'Tool observations must belong to this authenticated run.',
    'ledger_goal_open_limit': 'This conversation already has three active goals. Finish or pause one first.',
    'ledger_goal_limit': 'This conversation has reached the goal limit.',
}


def blocker_list(raw):
    items = json.loads(raw)
    if not isinstance(items, list) or len(items) > 8:
        raise argparse.ArgumentTypeError('blockers must be a JSON array with at most eight entries')
    for item in items:
        text = item.get('text') if isinstance(item, dict) else item
        if not isinstance(text, str) or not text.strip() or '\n' in text or '\r' in text:
            raise argparse.ArgumentTypeError('each note needs one line of text')
    return items


def goal_blockers(raw):
    items = blocker_list(raw)
    for item in items:
        who = item.get('owner') if isinstance(item, dict) else None
        kind, _, name = (who if isinstance(who, str) else '').partition(':')
        if who != 'owner' and not (kind in ('chat', 'person', 'machine') and name.strip()):
            raise argparse.ArgumentTypeError('each blocker says who must act: {"text": "...", "owner": "owner"}, '
                                             'or "chat:NAME", "person:NAME", "machine:NAME" as its owner')
    return items


def add_parsers(mutation):
    switch = mutation('goals-on', 'Switch the goals of this chat on because the owner asked for it.')
    switch.add_argument('source_message_id', help='Core message id of what the owner wrote on WhatsApp, in any of his chats')
    update = mutation('goal-update', 'Create a goal or record changed goal facts.')
    update.add_argument('goal_id')
    update.add_argument('--title', help='required on the first update, then fixed')
    update.add_argument('--target', help='what is reached, for example "50 per week"; "" clears it')
    update.add_argument('--due', help='last day, YYYY-MM-DD; "" clears it')
    update.add_argument('--expected-revision', type=int, help='goal revision from snapshot; needed to set or change the target or date of a recorded goal')
    update.add_argument('--status', choices=('active', 'paused', 'done', 'failed', 'unknown'))
    update.add_argument('--owner', choices=('owner', 'agent', 'coordinator', 'unknown'))
    update.add_argument('--as-of-ms', type=int)
    update.add_argument('--progress')
    update.add_argument('--next-step', help='current concrete milestone for the thread goal')
    update.add_argument('--blockers', type=goal_blockers, metavar='JSON_ARRAY',
                        help='the whole list with text, owner (who must act) and since_ms (optional); [] when nothing blocks')
    for field in ('evidence', 'linked-task-ids'):
        update.add_argument(f'--{field}', type=json.loads, metavar='JSON_ARRAY',
                            help='replace this list, use [] to clear it')
    propose = mutation('goal-propose', 'Ask the owner to approve a new objective or direction.')
    propose.add_argument('goal_id')
    propose.add_argument('--objective', required=True)
    propose.add_argument('--next-recommendation', required=True)
    event = mutation('goal-event', 'Record a terminal run result or current tool invocation outcome.')
    event.add_argument('goal_id')
    event.add_argument('--event-kind', required=True, choices=('completed', 'failed'))
    event.add_argument('--run-id', required=True)
    event.add_argument('--tool-ref', help='stable invocation identifier within the authenticated run')
    event.add_argument('--reason-code', required=True)


def build(args, uuid_arg, error):
    if args.action == 'goals-on':
        return {'kind': 'goals.on', 'source_message_id': uuid_arg(args.source_message_id, 'invalid_message_id')}
    command = {'kind': args.action.replace('-', '.'), 'goal_id': uuid_arg(args.goal_id, 'invalid_goal_id')}
    fields = {
        'goal-update': ('title', 'target', 'due', 'expected_revision', 'status', 'owner', 'as_of_ms', 'progress', 'next_step', 'evidence', 'blockers', 'linked_task_ids'),
        'goal-propose': ('objective', 'next_recommendation'),
        'goal-event': ('event_kind', 'run_id', 'tool_ref', 'reason_code'),
    }
    for field in fields[args.action]:
        value = getattr(args, field)
        if value is not None:
            command[field] = uuid_arg(value, 'invalid_run_id') if field == 'run_id' else value
    return command


def snapshot_lines(snapshot):
    goals = snapshot.get('goals') or []
    if not goals and not snapshot.get('goals_enabled'):
        return []
    status = 'enabled' if snapshot.get('goals_enabled') else 'disabled'
    out = [f'Goals: {snapshot.get("goals_total", len(goals))} ({status})']
    if run_id := snapshot.get('run_id'):
        out.append(f'Current run: {run_id}')
    for priority, goal in enumerate(goals, 1):
        out.append(f'{goal.get("priority", priority)}. {goal["title"]} [{goal["status"]}] (goal id {goal["id"]})')
        out.append(f'    objective: {goal.get("objective") or "unknown"}')
        out.append(f'    target: {goal.get("target") or "none"} | due: {goal.get("due") or "none"} | {goal.get("pace") or "paused"} | revision: {goal.get("revision")}')
        out.append(f'    owner: {goal["owner"]} | as_of_ms: {goal.get("as_of_ms") or "unknown"}')
        for field in ('progress', 'evidence', 'linked_task_ids', 'source_failure', 'next_recommendation'):
            if goal.get(field):
                out.append(f'    {field}: {json.dumps(goal[field], ensure_ascii=False)}')
        for note in goal.get('blockers') or []:
            note = {'text': note} if isinstance(note, str) else note
            out.append(f'    blocker: {note["text"]} | who must act: {note.get("owner") or "not said yet"} | since_ms: {note.get("since_ms") or "unknown"}')
        for gate in (goal.get('work_fields') or {}).get('gates') or []:
            out.append(f'    action gate: {json.dumps(gate, ensure_ascii=False)}')
        if not goal.get('linked_task_ids'):
            out.append('    No task')
        if decision := goal.get('pending_decision'):
            out.append(f'    pending owner decision: {decision["short_ref"]} {decision.get("context", "")}')
            out.append(f'    proposed next move: {decision.get("recommended", "")}')
    return out
