"""A paginated client for runner-scoped Core projections."""
from collections.abc import Iterator
from http.client import HTTPConnection, HTTPException
import json
import os
from pathlib import Path
import re
import socket
import stat
import struct
import sys
from urllib.parse import urlencode
from uuid import UUID

MAX_BODY = 2 * 1024 * 1024
MAX_PAGES = 100
# Core permits 16,000 UTF-8 bytes per post. JSON can use six bytes to
# encode one byte of control text, with room here for metadata and framing.
POST_PAGE_LIMIT = 16
POST_MAX_PAGES = 625
PEER_CREDENTIALS = struct.Struct("3i")


class ReadRefused(Exception):
    pass


def check_socket_path(path: Path, uid: int) -> None:
    if not path.is_absolute() or path.anchor != "/" or ".." in path.parts:
        raise ReadRefused("core_read_socket")
    for parent in path.parents:
        info = parent.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid not in (0, uid) or info.st_mode & 0o022:
            raise ReadRefused("core_read_socket")
    info = path.lstat()
    if not stat.S_ISSOCK(info.st_mode) or info.st_uid not in (0, uid) or info.st_mode & 0o007:
        raise ReadRefused("core_read_socket")


class CoreConnection(HTTPConnection):
    def __init__(self, path: Path, uid: int):
        super().__init__("localhost", timeout=5)
        self.path, self.uid = path, uid

    def connect(self) -> None:
        check_socket_path(self.path, self.uid)
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stream:
            stream.settimeout(self.timeout)
            stream.connect(str(self.path))
            raw = stream.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, PEER_CREDENTIALS.size)
            _, uid, _ = PEER_CREDENTIALS.unpack(raw)
            if uid != self.uid:
                raise ReadRefused("core_read_peer")
            self.sock = stream.dup()


def request(route: str, *, query=None, grant_check=None) -> dict:
    try:
        # Both values come from Root-controlled invocation setup.
        path = Path(os.environ["ORKESTR_CORE_READ_SOCKET"])
        uid = int(os.environ["ORKESTR_CORE_READ_UID"])
        if not 0 <= uid < 2**32 - 1:
            raise ReadRefused("core_read_peer")
        credential_dir = Path(os.environ["CREDENTIALS_DIRECTORY"])
        with (credential_dir / "core-read").open("rb") as stream:
            token = stream.read(66).strip().decode("ascii")
        if not re.fullmatch(r"[a-f0-9]{64}", token):
            raise ReadRefused("core_read_credential")
        if not re.fullmatch(r"[a-z0-9-]+(?:/[a-zA-Z0-9._~-]+)*", route) or any(
            part in (".", "..") for part in route.split("/")
        ):
            raise ReadRefused("core_read_route")
        connection = CoreConnection(path, uid)
        try:
            target = f"/api/v2/capability-read/{route}?{urlencode(query or {})}"
            headers = {"x-orkestr-capability-token": token}
            method, body = "GET", None
            if grant_check is not None:
                if not re.fullmatch(r"conversations/[a-f0-9-]+/grant-check", route):
                    raise ReadRefused("core_read_route")
                method, body = "POST", json.dumps(grant_check)
                headers["Content-Type"] = "application/json"
            connection.request(method, target, body=body, headers=headers)
            response = connection.getresponse()
            if response.status != 200:
                raise ReadRefused("core_read_status")
            raw = response.read(MAX_BODY + 1)
        finally:
            connection.close()
        if len(raw) > MAX_BODY:
            raise ReadRefused("core_read_size")
        value = json.loads(raw)
        if not isinstance(value, dict):
            raise ReadRefused("core_read_shape")
        return value
    except (HTTPException, KeyError, OSError, TypeError, ValueError):
        raise ReadRefused("core_read_unavailable") from None


def chat_route(conversation: str, suffix: str = "") -> str:
    chat = UUID(conversation)
    if not chat.int:
        raise ValueError("nil_conversation")
    return f"conversations/{chat}{suffix}"


def pages(route: str, *, item_key="items", **filters: str | int) -> Iterator:
    try:
        is_posts = route == "posts"
        if is_posts:
            filters["limit"] = min(int(filters.get("limit", POST_PAGE_LIMIT)), POST_PAGE_LIMIT)
        cursor = 0
        cursor_ms = None
        for _ in range(POST_MAX_PAGES if is_posts else MAX_PAGES):
            query = dict(filters)
            if cursor:
                query["after"] = cursor
            if cursor_ms is not None:
                query["after_ms"] = cursor_ms
            page = request(route, query=query)
            items = page[item_key]
            limit = filters.get("limit", 100)
            item_type = str if item_key == "rule_ids" else dict
            if (not isinstance(items, list) or len(items) > limit
                    or not all(isinstance(item, item_type) for item in items)):
                raise ReadRefused("core_read_items")
            following = page["next_after"]
            if following is None:
                yield from items
                return
            if type(following) is not int or following <= 0:
                raise ReadRefused("core_read_cursor")
            if is_posts:
                following_ms = page["next_after_ms"]
                if (type(following_ms) is not int or following_ms < 0
                        or cursor_ms is not None and (following_ms, following) <= (cursor_ms, cursor)):
                    raise ReadRefused("core_read_cursor")
                cursor_ms = following_ms
            elif following <= cursor:
                raise ReadRefused("core_read_cursor")
            cursor = following
            yield from items
    except (KeyError, TypeError, ValueError):
        raise ReadRefused("core_read_shape") from None
    raise ReadRefused("core_read_page_bound")



def emit(observe) -> int:
    try:
        result = observe()
    except (KeyError, OSError, ReadRefused, TypeError, ValueError):
        print('{"status":"observation_refused"}', file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0
