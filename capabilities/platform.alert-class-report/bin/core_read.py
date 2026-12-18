"""A paginated client for runner-scoped Core projections."""
from collections.abc import Iterator
from http.client import HTTPConnection, HTTPSConnection, HTTPException
import json
import os
from pathlib import Path
import re
from urllib.parse import urlencode, urlsplit

MAX_BODY = 2 * 1024 * 1024
MAX_PAGES = 100


class ReadRefused(Exception):
    pass


def pages(route: str, **filters: str | int) -> Iterator[dict]:
    try:
        origin = urlsplit(os.environ["ORKESTR_CORE_READ_ORIGIN"])
        credential_dir = Path(os.environ["CREDENTIALS_DIRECTORY"])
        with (credential_dir / "core-read").open("rb") as stream:
            token = stream.read(66).strip().decode("ascii")
        if not re.fullmatch(r"[a-f0-9]{64}", token):
            raise ReadRefused("core_read_credential")
        if (
            not origin.hostname or origin.username is not None
            or origin.path not in ("", "/") or origin.query or origin.fragment
            or not (
                origin.scheme == "https"
                or origin.scheme == "http" and origin.hostname in ("127.0.0.1", "::1")
            )
        ):
            raise ReadRefused("core_read_origin")
        connection_type = HTTPSConnection if origin.scheme == "https" else HTTPConnection
        cursor = 0
        for _ in range(MAX_PAGES):
            connection = connection_type(origin.hostname, origin.port, timeout=5)
            try:
                query = urlencode({**filters, "after": cursor})
                connection.request("GET", f"/api/v2/capability-read/{route}?{query}",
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
            if not isinstance(items, list) or len(items) > 100 or not all(isinstance(item, dict) for item in items):
                raise ReadRefused("core_read_items")
            yield from items
            following = page["next_after"]
            if following is None:
                return
            if type(following) is not int or following <= cursor or not items:
                raise ReadRefused("core_read_cursor")
            cursor = following
    except (HTTPException, KeyError, OSError, TypeError, ValueError):
        raise ReadRefused("core_read_unavailable") from None
    raise ReadRefused("core_read_page_bound")
