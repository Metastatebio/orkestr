"""Owner chat and read-only watch of a served conversation, from a terminal.

Each typed line becomes an owner-authored message, saved and then admitted
into the conversation's work window with the web composer's rules: wait while
work settles, a fresh request after a conflict, the same idempotent request
after a transient failure. The conversation's progress updates and accepted
answers stream back in event order; the adapter mirrors the messages and
answers to the bound WhatsApp group like messages typed in the web app.
`/status` shows the work phase, `/exit`, Ctrl-D or Ctrl-C leaves; a second
Ctrl-C abandons a message still being sent. Read-only mode only streams.
"""
import importlib.util
from pathlib import Path
import queue
import signal
import sys
import threading
import time
import uuid


def _sibling(name):
    module = sys.modules.get(name)
    if module is None:
        spec = importlib.util.spec_from_file_location(name, Path(__file__).resolve().with_name(f'{name}.py'))
        module = importlib.util.module_from_spec(spec)
        sys.modules[name] = module
        spec.loader.exec_module(module)
    return module


SESSION = _sibling('native_attach_session')
AttachError, UNDEFINED = SESSION.AttachError, SESSION.UNDEFINED
prop, clean, js_text, js_truthy, is_uuid = SESSION.prop, SESSION.clean, SESSION.js_text, SESSION.js_truthy, SESSION.is_uuid
try_call, conversation_path = SESSION.try_call, SESSION.conversation_path

NEWEST_SEQUENCE = 9007199254740991
UPDATES_PAGE = 100
SETTLE_WAIT_MS = 3000
ADMIT_DEADLINE_MS = 10 * 60_000
WINDOW_CONFLICTS_MAX = 3
TRANSIENT_MAX = 6
PROMPT = 'you> '
_STOP = object()


def _object(value):
    return value if isinstance(value, dict) else {}


def _sequence(value):
    return value if SESSION.is_finite_number(value) else None


def send_owner_message(session, target, text, sleep, notify=lambda notice: None, now=None, cancelled=lambda: False):
    """Save one owner message, then admit it into the conversation's window."""
    now = now or (lambda: int(time.time() * 1000))
    conversation = target['conversation_id']
    client_message_id = f'cli-attach-{uuid.uuid4()}'
    deadline = now() + ADMIT_DEADLINE_MS
    receipt = None
    attempt = 1
    while receipt is None:
        if cancelled():
            return {'ok': False, 'notice': 'Left before V2 confirmed the message. Check the chat before sending it again.'}
        saved = try_call(session, 'POST', conversation_path(target, '/messages'),
                         {'client_message_id': client_message_id, 'text': text, 'author': 'owner'})
        status = saved.status if saved else None
        body = _object(saved.json) if saved else {}
        sequence = _sequence(body.get('sequence'))
        if (status in (200, 202) and is_uuid(body.get('message_id', UNDEFINED)) and is_uuid(body.get('event_id', UNDEFINED))
                and sequence is not None and sequence > 0):
            receipt = body
        elif status in (400, 403, 404, 409, 413, 422):
            message = body.get('message')
            return {'ok': False, 'notice': f"Not sent: {js_text(message) if js_truthy(message) else f'HTTP {status}'}"}
        elif attempt >= 3:
            return {'ok': False, 'notice': 'Not sent: V2 did not confirm the message. Check the chat before sending again.'}
        else:
            sleep(1000 * attempt)
        attempt += 1
    message_id = receipt['message_id']

    def failed(notice):
        return {'ok': False, 'messageId': message_id, 'notice': notice}

    def sent(notice):
        return {'ok': True, 'messageId': message_id, 'notice': notice}

    request = None
    conflicts = transient = 0
    waiting = False
    while True:
        if cancelled():
            return failed('Left before work started; the message is saved in the chat.')
        if now() > deadline:
            return failed('Saved, but work was not confirmed in time. Check the chat.')
        if request is None:
            window = try_call(session, 'GET', conversation_path(target, '/window'))
            window_status = window.status if window else None
            status = window.json if window_status == 200 and isinstance(window.json, dict) else None
            valid = status is not None and status.get('conversation_id') == conversation and is_uuid(status.get('window_id', UNDEFINED))
            if window_status != 204 and not valid:
                transient += 1
                if transient > TRANSIENT_MAX:
                    return failed('Saved. Work status unavailable; check the chat.')
                sleep(1000 * transient)
                continue
            if status is not None and status.get('state') not in ('active', 'closed'):
                if not waiting:
                    notify('Saved. Waiting for the current work to settle...')
                waiting = True
                sleep(SETTLE_WAIT_MS)
                continue
            request = {'request_key': str(uuid.uuid4()), 'input_message_id': message_id,
                       'input_event_id': receipt['event_id'], 'input_request_key': client_message_id}
            if status is None:
                request['expected_generation'] = 0
            elif 'generation' in status:
                request['expected_generation'] = status['generation']
            state = status.get('state') if status else None
            request['window_id'] = status['window_id'] if state == 'active' else None
            request['predecessor_window_id'] = status['window_id'] if state == 'closed' else None
        admitted = try_call(session, 'POST', conversation_path(target, '/window'), request)
        admitted_status = admitted.status if admitted else None
        body = _object(admitted.json) if admitted else {}
        same = (body.get('request_key') == request['request_key']
                and body.get('input_message_id') == request['input_message_id'])
        if admitted_status in (200, 201) and same and prop(body, 'status', 'conversation_id') == conversation:
            return sent('Sent. Added to the running turn.' if js_truthy(request['window_id']) else 'Sent. Waiting for a reply.')
        if admitted_status == 202 and same and body.get('conversation_id') == conversation and body.get('state') != 'withdrawn':
            position = body.get('position')
            return sent(f"Sent. Queued{f' (position {js_text(position)})' if js_truthy(position) else ''}.")
        if admitted_status == 409 and body.get('code') == 'restricted_conversation':
            return failed('Saved, but nothing runs here. Restricted threads no longer exist.')
        if admitted_status in (409, 202):
            request = None
            conflicts += 1
            if conflicts >= WINDOW_CONFLICTS_MAX:
                return failed('Saved, but work could not start. Finish or stop the current work, then send again.')
            sleep(1000)
            continue
        if admitted_status in (400, 403, 404, 422):
            code = body.get('code')
            return failed(f"Saved, but work could not start ({js_text(code) if js_truthy(code) else f'HTTP {admitted_status}'}).")
        transient += 1
        if transient > TRANSIENT_MAX:
            return failed('Saved. Work not confirmed; check the chat.')
        sleep(1000 * transient)


def read_updates(session, target, query):
    response = session.call('GET', conversation_path(target, f'/updates?{query}'))
    body = _object(response.json)
    if (response.status != 200 or body.get('conversation_id') != target['conversation_id']
            or not isinstance(body.get('updates'), list)):
        raise AttachError('v2_attach_updates_unavailable', f'run updates answered HTTP {response.status}')
    return body


def payload_text(session, target, update):
    if js_truthy(update.get('payload_removed')):
        return '(removed)'
    response = session.call('GET', conversation_path(target, f"/payloads/{js_text(update.get('payload_id', UNDEFINED))}"))
    if response.status != 200:
        return f'(update unavailable: HTTP {response.status})'
    text = prop(response.json, 'text')
    return text if isinstance(text, str) else '(removed)'


def format_update(update, text, label):
    at = ''
    if SESSION.is_finite_number(update.get('observed_at_ms')):
        try:
            at = f"{SESSION.iso_ms(update['observed_at_ms'])[11:19]}Z"
        except ValueError:
            at = ''
    kind = 'answer' if js_truthy(update.get('final_answer')) else 'update'
    return f'\n-- {label} {kind} {at}\n{js_text(text).rstrip()}\n\n'


def stream_updates(session, target, cursor, emit, label):
    """Interim updates and accepted answers from `cursor` on, in event order. Returns the new cursor."""
    after = cursor
    for _ in range(5):
        result = read_updates(session, target, f'after_sequence={js_text(after)}&limit={UPDATES_PAGE}')
        for update in result['updates']:
            sequence = _sequence(update.get('sequence')) if isinstance(update, dict) else None
            if sequence is None or not sequence > after:
                continue
            emit(format_update(update, payload_text(session, target, update), label), update)
            after = sequence
        if result.get('next_after_sequence') is None:
            break
    return after


class _Chat:
    def __init__(self, session, target, ctx, label, phase, interactive):
        self.session, self.target, self.ctx, self.label = session, target, ctx, label
        self.out = ctx.stdout
        self.interactive = interactive
        self.terminal = interactive and ctx.stdin.isatty() and self.out.isatty()
        self.closed = self.leaving = self.abandoned = self.sending = self.awaiting = False
        self.last_phase = phase
        self.wake = threading.Event()
        self.output = threading.RLock()
        self.state = threading.RLock()
        self.work = queue.Queue()
        self.sender = None

    def write(self, text):
        with self.output:
            self.out.write(text)
            self.out.flush()

    def emit(self, text):
        with self.output:
            if self.terminal and not self.leaving:
                self.out.write(f'\r\x1b[K{text}{PROMPT}')
            else:
                self.out.write(text)
            self.out.flush()

    def stop(self):
        self.closed = True
        self.wake.set()

    def leave(self):
        """The input closed: finish what is being sent, then stop."""
        with self.state:
            if self.leaving:
                return
            self.leaving = True
        if self.sending:
            self.write('\nFinishing the message being sent (Ctrl-C again leaves now)...\n')
        self.work.put(_STOP)

    def on_sigint(self, signum, frame):
        if self.interactive and not self.leaving:
            return self.leave()
        self.abandoned = True
        self.stop()

    def phase_line(self, always=False):
        execution = try_call(self.session, 'GET', conversation_path(self.target, '/execution'))
        phase = (clean(prop(execution.json, 'phase')) or 'idle') if execution and execution.status == 200 else 'unknown'
        if always or phase != self.last_phase:
            self.emit(f'... {self.label}: {phase}\n')
        self.last_phase = phase

    def read_lines(self):
        while not self.leaving:
            try:
                line = self.ctx.stdin.readline()
            except (OSError, ValueError):
                line = ''
            if self.leaving or not line:
                break
            text = line.strip()
            if not text:
                self.write(PROMPT)
                continue
            if text in ('/exit', '/quit'):
                break
            self.work.put(text)
        self.leave()

    def send_lines(self):
        while True:
            text = self.work.get()
            if text is _STOP:
                return self.stop()
            if self.abandoned:
                continue
            try:
                if text == '/status':
                    self.phase_line(True)
                    continue
                self.sending = True
                result = send_owner_message(self.session, self.target, text, self.ctx.sleep,
                                            notify=lambda notice: self.emit(f'{notice}\n'), now=self.ctx.now,
                                            cancelled=lambda: self.abandoned)
                if result['ok']:
                    self.awaiting = True
                self.emit(f"{result['notice']}\n")
            except Exception as error:
                self.emit(f'Not sent: {error}\n')
            finally:
                self.sending = False

    def start(self):
        threading.Thread(target=self.read_lines, name='attach-input', daemon=True).start()
        self.sender = threading.Thread(target=self.send_lines, name='attach-send', daemon=True)
        self.sender.start()
        self.write(PROMPT)

    def finish(self):
        """Wait for the messages already typed, unless they were abandoned."""
        self.leaving = True
        if self.sender is not None and not self.abandoned:
            self.work.put(_STOP)
            self.sender.join()


def run_chat(target, session, agent, ctx, read_only=False, interval_ms=0, timeout_ms=0, history=1):
    out = ctx.stdout
    label = '/'.join(value for value in (agent['provider'], agent['model']) if value) or 'agent'
    poll_ms = max(500, interval_ms or 2000)
    deadline = ctx.now() + timeout_ms if timeout_ms else 0
    web = SESSION.target_summary(target, agent)['web']
    effort = f" (effort {agent['reasoning_effort']})" if agent['reasoning_effort'] else ''
    out.write('\n'.join([
        f"Orkestr V2 chat (conversation {target['conversation_id']})",
        f"Agent: {label}{effort}, currently {agent['phase']}.",
        'Read-only: watching run updates; nothing you type is sent. Ctrl-C leaves.' if read_only else
        'Owner chat through V2 (not the native session): each line is an owner message, run by the chat\'s V2 agent; '
        'the WhatsApp group sees it too. /status shows the work phase; /exit or Ctrl-D leaves.',
        f'Web: {web}',
        '',
    ]))
    newest = read_updates(session, target, f'before_sequence={NEWEST_SEQUENCE}&limit={min(UPDATES_PAGE, max(1, history or 1))}')
    updates = [update for update in newest['updates'] if isinstance(update, dict)]
    cursor = max([0] + [s for s in (_sequence(update.get('sequence')) for update in updates) if s is not None])
    if history > 0:
        for update in updates:
            out.write(format_update(update, payload_text(session, target, update), f'{label} (earlier)'))
    out.flush()
    chat = _Chat(session, target, ctx, label, agent['phase'], interactive=not read_only)

    def on_update(text, update):
        chat.emit(text)
        if js_truthy(update.get('final_answer')):
            chat.awaiting = False

    main = threading.current_thread() is threading.main_thread()
    previous = signal.signal(signal.SIGINT, chat.on_sigint) if main else None
    try:
        if chat.interactive:
            chat.start()
        polls = 0
        while not chat.closed:
            try:
                cursor = stream_updates(session, target, cursor, on_update, label)
            except Exception as error:
                chat.emit(f"(updates unavailable: {getattr(error, 'code', None) or error}; retrying)\n")
            polls += 1
            if chat.awaiting and polls % 3 == 0:
                chat.phase_line()
            if deadline and ctx.now() >= deadline:
                break
            if chat.closed:
                break
            ctx.poll_wait(chat.wake, poll_ms)
        chat.finish()
        if chat.awaiting:
            chat.write("Left while the agent is still working; its answer will appear in the chat.\n")
    finally:
        chat.leaving = True
        if main:
            signal.signal(signal.SIGINT, previous if previous is not None else signal.SIG_DFL)
    return 0
