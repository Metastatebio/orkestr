"""Closed no-tools interrupt observations; private JSON is not Core authority."""
import json
import uuid
from protocol import MAX_OUTPUT_FRAME, MAX_REPLY_BYTES, clip_with_note, exact, require


def text_blocks(content, tools=False):
    """Closed content: forward text only; drop bounded reasoning blocks.

    Full-access sessions additionally drop tool call/result blocks. They stay
    in the native transcript; only assistant text becomes Orkestr progress.
    """
    blocks = []
    for block in content:
        require(isinstance(block, dict))
        if block.get("type") in ("thinking", "redacted_thinking"):
            require(set(block) <= {"type", "thinking", "signature", "data"}
                    and all(isinstance(block[k], str) for k in block))
            continue
        if tools and block.get("type") != "text":
            require(isinstance(block.get("type"), str) and 0 < len(block["type"]) <= 64)
            continue
        exact(block, ("type", "text"))
        require(block["type"] == "text" and isinstance(block["text"], str))
        # The delivered reply: over Core's progress bound it is cut with a
        # note, never refused (a refusal ended the run with nothing delivered).
        blocks.append({"type": "text", "text": clip_with_note(block["text"])})
    return blocks


def canonical(value):
    require(isinstance(value, str))
    try:
        require(str(uuid.UUID(value)) == value)
    except ValueError:
        require(False)
    return value


def correlated(frame, native, message):
    require(frame.get('session_id') == native and frame.get('user_message_uuid') == message)
    if 'user_message_uuids' in frame:
        require(frame['user_message_uuids'] == [message])


class ClaudeControl:
    def __init__(self, outer, frame, native, message, setup_id, tools=False):
        exact(frame, ('type', 'request_id', 'request'))
        require(frame['type'] == 'control_request')
        key = frame['request_id']
        require(isinstance(key, str) and 0 < len(key.encode()) <= 128
                and not any(ord(c) < 32 or ord(c) == 127 for c in key) and key != setup_id)
        exact(frame['request'], ('subtype', 'cancel_queued', 'for_user_message_uuids'))
        require(frame['request']['subtype'] == 'interrupt'
                and frame['request']['cancel_queued'] is False
                and frame['request']['for_user_message_uuids'] == [canonical(message)])
        self.outer, self.key, self.native, self.message = outer, key, native, message
        self.tools = tools
        self.ack = False
        self.terminal = None
        self.notices = 0
        self.notice_ids = set()

    def response(self, frame):
        require(not self.ack)
        exact(frame, ('type', 'response'))
        require(frame['type'] == 'control_response')
        response = frame['response']
        require(isinstance(response, dict))
        pending = ('pending_permission_requests', 'pending_user_dialog_requests')
        require(set(response) <= {'subtype', 'request_id', 'response', *pending})
        require(all(response[k] == [] for k in pending if k in response))
        require(response.get('subtype') == 'success' and response.get('request_id') == self.key)
        ack = response.get('response')
        require(isinstance(ack, dict) and set(ack) in ({'turn'}, {'turn', 'still_queued'}))
        # Installed CLIs also report the queue they kept; cancel_queued=false
        # was requested and no further input was ever queued on this channel.
        require(ack['turn'] == 'stopped' and ack.get('still_queued', []) == [])
        self.ack = True
        return {'type':'control_response', 'response':{'subtype':'success',
                'request_id':self.key, 'response':{'turn':'stopped'}}}

    def result(self, frame, telemetry):
        require(self.terminal is None)
        correlated(frame, self.native, self.message)
        require(frame.get('parent_tool_use_id') is None)  # A subagent's end is not the run's.
        value = canonical(frame.get('uuid'))
        require(value not in (self.native, self.message) and value not in telemetry
                and value not in self.notice_ids)
        # Everything else in the frame is the CLI's own account of the turn. It
        # is dropped below, so a newer CLI may add to it.
        # A full-access turn interrupted during a tool call reports aborted_tools;
        # both are the native interrupted terminal for this exact input.
        reasons = ('aborted_streaming', 'aborted_tools') if self.tools else ('aborted_streaming',)
        require(frame.get('subtype') == 'error_during_execution'
                and frame.get('is_error') is True
                and frame.get('terminal_reason') in reasons)
        # Raw errors, usage, model/account metadata and result text never escape.
        self.terminal = value
        return {'type':'result', 'session_id':self.native, 'uuid':value,
                'user_message_uuid':self.message, 'subtype':'error_during_execution',
                'is_error':True, 'terminal_reason':'aborted_streaming'}

    def notice(self, frame, telemetry):
        # Bounded discard only. No control/tool/system passthrough or authority.
        require(self.terminal is None and self.notices < (1024 if self.tools else 128))
        kind = frame.get('type')
        if self.tools and kind in ('tool_progress', 'tool_use_summary', 'prompt_suggestion'):
            require(frame.get('session_id', self.native) == self.native and self.notices < 1024)
            self.notices += 1
            return
        require(kind in ('user', 'assistant', 'stream_event'))
        require(frame.get('session_id') == self.native)
        if self.tools:
            # Full access: tool/subagent traffic drains as a bounded discard.
            value = canonical(frame.get('uuid'))
            require(value not in (self.native, self.message) and value not in self.notice_ids
                    and value not in telemetry)
            self.notice_ids.add(value)
            self.notices += 1
            return
        if 'user_message_uuid' in frame:
            correlated(frame, self.native, self.message)
        if 'user_message_uuids' in frame:require(frame['user_message_uuids'] == [self.message])
        for key in ('isSynthetic','isReplay'):
            if key in frame:require(type(frame[key]) is bool)
        require(len(json.dumps(frame, allow_nan=False).encode()) <= MAX_OUTPUT_FRAME)
        if kind in ('user', 'assistant'):
            require(set(frame) <= {'type','session_id','uuid','user_message_uuid',
                'user_message_uuids','parent_tool_use_id','message','isSynthetic','isReplay',
                'timestamp','request_id','thinking_duration_ms','error','is_api_error_message'})
            require(frame.get('parent_tool_use_id') is None)
            canonical(frame.get('uuid'))
            message = frame.get('message')
            require(isinstance(message, dict) and {'role','content'} <= set(message)
                    and set(message) <= {'role','content','id','type','model','stop_reason',
                        'stop_sequence','usage','context_management','container',
                        'stop_details','input_transformations','diagnostics'})
            require(message['role'] == kind)
            content = message['content']
            if isinstance(content, str):
                require(len(content.encode()) <= MAX_REPLY_BYTES)
            else:
                require(isinstance(content, list) and len(content) <= 128)
                text_blocks(content)
        else:
            exact(frame, ('type','session_id','uuid','event','parent_tool_use_id'))
            canonical(frame['uuid'])
            require(frame['parent_tool_use_id'] is None)
            event = frame['event']
            require(isinstance(event, dict))
            # Only text deltas and structural stops; no tool/input JSON deltas.
            if event.get('type') == 'content_block_delta':
                exact(event, ('type','index','delta'))
                require(type(event['index']) is int and 0 <= event['index'] < 128)
                exact(event['delta'], ('type','text'))
                require(event['delta']['type'] == 'text_delta'
                        and isinstance(event['delta']['text'], str)
                        and len(event['delta']['text'].encode()) <= 8192)
            else:
                require(event.get('type') in ('content_block_stop','message_stop'))
                exact(event, ('type','index') if event['type']=='content_block_stop' else ('type',))
                if 'index' in event:require(type(event['index']) is int and 0 <= event['index'] < 128)
        value = canonical(frame['uuid'])
        require(value not in (self.native,self.message) and value not in self.notice_ids
                and value not in telemetry)
        self.notice_ids.add(value)
        self.notices += 1
