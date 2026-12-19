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
from urllib.parse import urlencode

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


def pages(route: str, **filters: str | int) -> Iterator[dict]:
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

        is_posts = route == "posts"
        if is_posts:
            filters["limit"] = min(int(filters.get("limit", POST_PAGE_LIMIT)), POST_PAGE_LIMIT)
        cursor = 0
        cursor_ms = None
        for _ in range(POST_MAX_PAGES if is_posts else MAX_PAGES):
            connection = CoreConnection(path, uid)
            try:
                query = dict(filters)
                if cursor:
                    query["after"] = cursor
                if cursor_ms is not None:
                    query["after_ms"] = cursor_ms
                encoded = urlencode(query)
                connection.request("GET", f"/api/v2/capability-read/{route}?{encoded}",
                                   headers={"x-orkestr-capability-token": token})
                response = connection.getresponse()
                if response.status != 200:
                    raise ReadRefused("core_read_status")
                body = response.read(MAX_BODY + 1)
            finally:
                connection.close()
            if len(body) > MAX_BODY:
                raise ReadRefused("core_read_size")
            page = json.loads(body)
            items = page["items"]
            limit = filters["limit"] if is_posts else 100
            if (not isinstance(items, list) or len(items) > limit
                    or not all(isinstance(item, dict) for item in items)):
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
    except (HTTPException, KeyError, OSError, TypeError, ValueError):
        raise ReadRefused("core_read_unavailable") from None
    raise ReadRefused("core_read_page_bound")
