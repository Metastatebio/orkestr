"""Goal commands and snapshot output for the installed ledger tool."""
import argparse
import json

ACTIONS = ('goals-on', 'goal-update', 'goal-propose', 'goal-event', 'goal-iteration-result', 'goal-iteration-decide')

DECISION_EXAMPLES = """Examples for --decision (pass one JSON object in single quotes):
  '{"state":"continue","action":"Verify the clean sample","reason":"Its manifest matches","alternatives":[{"action":"Reuse the damaged sample","reason":"Checksum failed"}]}'
  '{"state":"wait","actor":"Reviewer","condition":"Review is recorded","reason":"The sample needs review","dependency_key":"review-ready"}'
  '{"state":"owner_request","request_id":"00000000-0000-0000-0000-000000000001"}'
  '{"state":"stop","reason":"No useful permitted action remains"}'
  '{"state":"complete","expected_goal_revision":4}'
Use a live task dependency key or a scheduled task check for a wait decision.
The request ID must identify a blocking request on this task, which may be staged in the current turn.
A complete decision requires completion already verified by Core.
"""

INSTRUCTIONS = """
Goals
- Every chat with real work has one to three goals. Each says what is reached (--target, for example "50 per week") by its last day (--due YYYY-MM-DD). Take both from what the owner already said and record them yourself, without a question or an approval. When he changes a goal in any words, change it at once. A target or date of a recorded goal needs --expected-revision from snapshot. On a conflict read the goal again; a newer change by the owner stays. Leave out a target or date he never said; Core lists a goal without a date for him.
- A new goal needs a new UUID, --title and --status active. A fourth open goal is refused: finish or merge one. A chat for tests or notices needs no goal.
- Give every new task its goal with task-set-goal, and link or close every open task without one.
- Core works on the active goals of a chat with its timer "Work on goals", once a day. When the owner wants another rhythm, change that timer with agent_timer.py upsert and the same label. A goal whose --next-check date (work-fields) has not come is passed over; clear the date when the wait ends earlier.
- Blockers of all goals are in the owner's list. In each session record the whole list again with goal-update --blockers '[{{"text": "Offer is missing", "owner": "person:Supplier"}}]'; that is the check, and a list nobody checks for a week leaves the owner's view. The owner is who must act: owner, chat:NAME, person:NAME or machine:NAME. Core keeps since when. Turn an old plain text into this form or drop it. If one is on the owner, ask him once with a question; his answer clears it.
- Use goals-on only when the owner asked for goals, for this chat or for all chats, and give it the Core message id of that request. If he switched goals off in this chat, only a new request from him about goals counts; any other later message does not, even though Core accepts its id. Without such a request goals stay off.
Continuous work
- Reuse relevant recorded goals. Preserve the owner's accepted objective and done condition. Use goal-update for changed progress, specific blockers and next recommendation, and goal-propose for a proposed objective change. Reuse an existing pending decision.
- goal-event records a verified run or tool outcome; it does not prove the goal is complete. Keep routine checks internal and distinguish useful output or learning from a measured goal outcome.
- At a meaningful work boundary, when a linked standing task has continuous work enabled, checkpoint the result and next step. Record work-progress for the task with checkpoint evidence citing the applied task-checkpoint event sequence.
- Run goal-iteration-result GOAL_ID [EVIDENCE_ID] --expected-goal-revision REV --expected-task-revision REV --expected-policy-revision REV --outcome OUTCOME --kind KIND. Choose progress, negative or inconclusive from the actual evidence. Use measurement for repeat checks, outcome_delta for a changed metric with new scoped evidence, or action_changed for a different action actually performed with fresh scoped checkpoint evidence. Editing or reordering --priorities alone is not progress. Use --outcome-metric for the comparable observed outcome. A missing kind is unknown. Two passes without verified progress use the highest-ranked authorized alternate when one exists.
- Take the authorized action most likely to change the outcome. If it fails, try a useful authorized alternative. Supply concrete ranked actions in --priorities and the action actually tried in --attempted-action. Classify ranked actions with --action-authority, an array of objects with action and authority. Use in_scope only within existing authorization. Use money, new_outreach, credentials, irreversible, or policy for a decision that needs the owner. Core schedules the in-scope alternate or opens one decision card.
- Record a gate only for a specific action. With work-fields --gates, give blocked_action and the specific failed_action or owner_policy. Keep the rest of the goal moving.
- Run goal-iteration-decide GOAL_ID EVIDENCE_ID --decision JSON with work.evidence_id from the result receipt. A planning recovery records only a decision and never repeats the work that produced the result. If the task must wait, record the observable condition that will let it resume. If no useful permitted action remains, record stop with its reason. An authenticated owner reply “continue” can release the abnormal-rate fuse; it does not approve a sensitive action. That requires the exact action's approval. A refusal or revised direction closes the proposed action.
""" + DECISION_EXAMPLES.replace("{", "{{").replace("}", "}}")

HINTS = {
    'ledger_goals_disabled': 'Goals are off for this conversation.',
    'ledger_goals_off_by_owner': 'The owner switched goals off after that message. They stay off until he asks again.',
    'ledger_goal_owner_authored': 'The owner sets the title, objective and status. Update the target, date, progress, blockers or the next step.',
    'ledger_goal_paused': 'The goal is paused. Record progress without changing its status.',
    'ledger_goal_invalid_as_of': 'Use a current observation time for changed facts.',
    'ledger_goal_decision_pending': 'The owner already has an open decision for this goal.',
    'ledger_goal_run_result_unverified': 'Core has no matching terminal run result in this conversation.',
    'ledger_goal_tool_run_mismatch': 'Tool observations must belong to this authenticated run.',
    'continuous_result_requires_checkpoint_evidence': 'Use work.evidence_id from a progress receipt for this task. Reported checkpoint evidence must cite this turn’s applied task-checkpoint event.',
    'continuous_wait_requires_dependency': 'Record a dated task check or a dependency that can be satisfied.',
    'continuous_choose_outcome': 'Choose a bounded next action, an owner request, a concrete wait, a reasoned stop, or verified completion.',
    'continuous_action_gated': 'This action has a recorded gate. Choose a useful authorized alternative.',
    'continuous_iteration_stale': 'The goal, task, permission or Stop boundary changed. Read snapshot before acting.',
    'continuous_no_progress_held': 'The standing task stopped after two unchanged passes. Check the recorded next action and any specific owner decision.',
    'continuous_exact_approval_required': 'Use the exact action’s approval card. A refusal or revised direction can close the proposal.',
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

    result = mutation('goal-iteration-result', 'Record a result supported by the standing task’s scoped evidence.')
    result.add_argument('goal_id')
    result.add_argument('evidence_id', nargs='?')
    result.add_argument('--expected-goal-revision', required=True, type=int)
    result.add_argument('--expected-task-revision', required=True, type=int)
    result.add_argument('--expected-policy-revision', required=True, type=int)
    result.add_argument('--outcome', required=True, choices=('progress', 'negative', 'inconclusive'))
    result.add_argument('--kind', choices=('measurement', 'outcome_delta', 'action_changed'))
    result.add_argument('--outcome-metric')
    result.add_argument('--attempted-action')
    result.add_argument('--priorities', type=json.loads, metavar='JSON_ARRAY')
    result.add_argument('--action-authority', type=json.loads, metavar='JSON_ARRAY')
    decide = mutation('goal-iteration-decide', 'Record one decision for an existing iteration.')
    decide.add_argument('goal_id')
    decide.add_argument('evidence_id')
    decide.add_argument('--decision', required=True, type=json.loads, metavar='JSON',
                        help='one structured decision object; see examples below')
    decide.epilog = DECISION_EXAMPLES
    decide.formatter_class = argparse.RawDescriptionHelpFormatter


def build(args, uuid_arg, error):
    if args.action == 'goals-on':
        return {'kind': 'goals.on', 'source_message_id': uuid_arg(args.source_message_id, 'invalid_message_id')}
    command = {'kind': args.action.replace('-', '.'), 'goal_id': uuid_arg(args.goal_id, 'invalid_goal_id')}
    if args.action in ('goal-iteration-result', 'goal-iteration-decide'):
        command['kind'] = 'goal.' + args.action.removeprefix('goal-').replace('-', '_')
        if args.evidence_id is not None:
            command['evidence_id'] = uuid_arg(args.evidence_id, 'invalid_evidence_id')
    fields = {
        'goal-update': ('title', 'target', 'due', 'expected_revision', 'status', 'owner', 'as_of_ms', 'progress', 'next_step', 'evidence', 'blockers', 'linked_task_ids'),
        'goal-propose': ('objective', 'next_recommendation'),
        'goal-event': ('event_kind', 'run_id', 'tool_ref', 'reason_code'),
        'goal-iteration-result': ('expected_goal_revision', 'expected_task_revision', 'expected_policy_revision', 'outcome'),
        'goal-iteration-decide': ('decision',),
    }
    for field in fields[args.action]:
        value = getattr(args, field)
        if value is not None:
            command[field] = uuid_arg(value, 'invalid_run_id') if field == 'run_id' else value
    if args.action == 'goal-iteration-result':
        if args.priorities is not None and (not isinstance(args.priorities, list) or
                                            any(not isinstance(item, str) or not item.strip() for item in args.priorities)):
            raise error(0, 'invalid_iteration_priorities')
        audit = {field: getattr(args, field) for field in
                 ('kind', 'outcome_metric', 'priorities', 'attempted_action', 'action_authority')
                 if getattr(args, field) is not None}
        if audit:
            command['iteration'] = audit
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
        out.append(f'    pass kind: {goal.get("kind", "unknown")}')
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
        if continuous := goal.get('continuous'):
            out.append(f'    continuous: {json.dumps(continuous, ensure_ascii=False)}')
        if decision := goal.get('pending_decision'):
            out.append(f'    pending owner decision: {decision["short_ref"]} {decision.get("context", "")}')
            out.append(f'    proposed next move: {decision.get("recommended", "")}')
    return out
