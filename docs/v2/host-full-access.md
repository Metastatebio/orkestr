# Host full access (operator opt-in, equivalent to host root)

An operator may opt an instance into V1-equivalent "full access". It is off by
default and only settable in the root-managed beta config, never from HTTP,
browser or model input. **When enabled it is equivalent to giving the model
host root** (the service user has passwordless sudo on typical hosts). Mount
lists, credential allowlists and path exclusions are **not a security
boundary** in this mode: everything the service user can reach is reachable.

Instance level, every conversation served by the instance:

```json
"host_full_access": {
  "providers": true,
  "environment": {"HOME": "/home/<service-user>", "PATH": "/usr/local/bin:/usr/bin:/bin"}
}
```

- Codex Deep and Fast sessions start with sandbox
  `danger-full-access` and approval `never`, and the pinned native runs
  directly on the host (`env -i` with exactly `environment`, cwd = role
  workspace): no provider namespace, seccomp filter, egress proxy or account
  mounts. Runtime and the provider broker both require the provider to report
  `dangerFullAccess`; without the opt-in they still require `readOnly`.
- The root manager starts the server with the service user's real
  supplementary groups instead of none.
- The release pins Codex's `codex-code-mode-host` beside the native
  (selected plan fields `code_mode_host` and `code_mode_host_sha256`, required
  exactly when providers use host access). Codex starts it from the native's
  own directory for every dynamic tool call; without it each call fails with
  `failed to spawn code-mode host: No such file or directory`.
- The native reads threads from the real `CODEX_HOME` (default
  `$HOME/.codex`), not from the role's private native state. When Core resumes
  a Deep or Fast thread that the sandboxed provider created earlier, the broker
  first copies that one rollout file from the role's private state into the
  host `CODEX_HOME` (never overwriting). Without it, Codex refuses the resume
  with `no rollout found` and the window open fails.
- The root manager follows the native's descendants as host commands: a
  descendant may run as another uid (`sudo`), reaped descendants no longer
  count against the per-window bound, and a tree that cannot be followed
  closes only that window instead of stopping the shared manager.
- Claude sessions are not used by beta windows and keep their restricted flags.

## Project folders

There is no setting for a project folder. An agent works in any folder that its
operating-system user can read and write, with its ordinary tools. If the folder
belongs to another user:

- give the agents' user its own ACL entry on it (`setfacl -R -m u:USER:rwX` and
  the same as a default entry, `-d`);
- name the folder in that user's own Git settings, for each provider home:
  `git config --global --add safe.directory /path/to/folder`. Git otherwise
  refuses it with `detected dubious ownership`.

The working directory from `conversation_workspaces` needs no Git entry; the
broker adds it for that conversation. A service plan of an earlier release may
still name `workspace_exec`, `additional_workspace_exec` and
`roles.workers`; the packager leaves them out.
