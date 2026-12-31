"""Explicit persistent service; the bounded entrypoint remains separate.

In this source tree most modules lie in topic folders. An installed package has
them all in one folder. The import name is codex_service.<module> in both.
"""
__path__ += [__path__[0] + "/" + topic for topic in (
    "accounts", "managed", "proofs", "resources", "sessions", "supervision", "tools")]
