"""A binding worker keeps one SQLite connection to its ledger across a pass.
Inside `Ledger.keep_connection()` only the entering thread reuses the connection; nested
blocks and other threads open their own, and no transaction or statement outlives a block.
Retires: W3-09/W3-10
"""
import contextlib
import os
import sqlite3
import threading
import weakref

from .export_changes import ExportConnection


class LedgerConnection(ExportConnection):
    """Remembers the cursors it hands out, so a block can close them all."""

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.block_cursors = weakref.WeakSet()

    def cursor(self, *args, **kwargs):
        cursor = super().cursor(*args, **kwargs)
        self.block_cursors.add(cursor)
        return cursor

    # sqlite3.Connection's own shortcuts create their cursor internally.
    def execute(self, sql, parameters=(), /):
        return self.cursor().execute(sql, parameters)

    def executemany(self, sql, parameters, /):
        return self.cursor().executemany(sql, parameters)

    def executescript(self, script, /):
        return self.cursor().executescript(script)

    def close_cursors(self):
        for cursor in list(self.block_cursors):
            cursor.close()
        self.block_cursors.clear()


def _identity(path):
    try:
        status = os.stat(path)
    except OSError:
        return None
    return status.st_dev, status.st_ino


class Connections:
    def __init__(self, path, timeout=5):
        self.path, self.timeout = path, timeout
        self._local = threading.local()

    def _open(self):
        db = sqlite3.connect(self.path, timeout=self.timeout, factory=LedgerConnection)
        try:
            db.execute("PRAGMA synchronous=FULL")
            db.close_cursors()
        except BaseException:
            db.close()
            raise
        return db

    def _kept(self):
        """This thread's kept connection, reopened when the file was replaced."""
        local = self._local
        db, identity = local.db, _identity(self.path)
        if db is not None and (identity is None or identity != local.identity):
            local.db = None
            db.close()
            db = None
        if db is None:
            db = self._open()
            identity = _identity(self.path)
            if identity is not None:
                local.db, local.identity = db, identity
        return db

    def _forget(self, db):
        if getattr(self._local, "db", None) is db:
            self._local.db = None
        db.close()

    @contextlib.contextmanager
    def keep(self):
        """Reuse one connection for this thread's blocks; close it at the end."""
        local = self._local
        if getattr(local, "keeping", False):
            yield  # Already kept by an outer call on this thread.
            return
        local.keeping, local.db, local.busy = True, None, False
        try:
            yield
        finally:
            db, local.db, local.keeping = local.db, None, False
            if db is not None:
                db.close()

    @contextlib.contextmanager
    def connect(self, on_export=None):
        """Commit on success, roll back on an error; see the module docstring."""
        local = self._local
        outer = getattr(local, "keeping", False) and not local.busy
        db = self._kept() if outer else self._open()
        kept = outer and local.db is db
        if outer:
            local.busy = True
        try:
            db.on_export = on_export
            with db:
                yield db
            db.close_cursors()
        except BaseException:
            self._forget(db)
            raise
        else:
            # Never reused with a transaction open (closing rolls it back).
            if not kept or db.in_transaction:
                self._forget(db)
        finally:
            if outer:
                local.busy = False
