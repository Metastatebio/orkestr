# Docs

New here? Start with [Set up with Docker](v2/local-docker-account-setup.md).
Want to change code? Read [Contributing](../.github/CONTRIBUTING.md) and the
[architecture decisions](architecture/README.md).
What is planned: [task list, goals, automation](roadmap.md).

## Install and run

- [Set up with Docker](v2/local-docker-account-setup.md), [Docker helper](v2/local-docker-installer.md)
- [Install without Docker](v2/local-install-product.md)
- [Open it at another address](v2/public-address.md), [listen inside a container](v2/container-bind.md)
- [Install as an app on your device](v2/installable-web-app.md)
- [Owner password and service credentials](v2/owner-credential-lifecycle.md)
- [Public and private parts](oss-managed-boundary.md)

## Use it

- Chats: [sidebar](v2/conversation-sidebar.md), [settings and desktops of a chat](v2/conversation-resources.md), [posts](v2/conversation-posts.md), [ask another chat](v2/thread-asks.md), [hand over work](v2/thread-work-handoffs.md)
- Goals and tasks: [task ledger](v2/task-ledger-architecture.md), [where the work of a chat is shown](v2/thread-work-interface.md), [questions to you](v2/thread-native-decisions.md)
- Timers: [calendar timers](v2/calendar-timers.md), [timers an agent sets](v2/agent-timers.md), [timers in the web app](v2/ui-timers.md)
- Files: [files panel](v2/workspace-files.md), [viewer](v2/file-viewer.md), [folder on your computer](v2/local-files.md), [encrypted uploads](v2/encrypted-browser-uploads.md), [encryption at rest](v2/attachment-encryption.md)
- Logins: [credentials](v2/credentials.md), [vault](v2/vault.md)
- [Inbox and alerts](v2/operator-alerts.md), [apps page](v2/app-links.md), [sites](v2/sites.md), [memory](v2/memory-service-api.md)
- Job tracker: [data and API](v2/tracker-store-api.md), [mail scan](v2/tracker-scan-actions.md)

## WhatsApp

- [New chat](v2/new-whatsapp-chat.md), [goals and tasks](whatsapp-goals-tasks.md), [read receipts and "typing"](whatsapp-read-receipts.md)
- How it works: [contract](architecture/whatsapp-contract.md), [incoming](architecture/whatsapp-ingress.md), [outgoing](architecture/whatsapp-egress.md), [how messages look](architecture/whatsapp-rendering-baseline.md)

## Agents and providers

- [One agent per chat](v2/single-agent-windows.md), [parallel turns](v2/parallel-deep.md), [what an agent knows about current work](v2/agent-work-context.md)
- [Claude in a chat](v2/claude-windows.md), [installed Claude CLI](v2/claude-installed-cli.md), [start a fresh Claude session](v2/claude-native-reset.md), [Codex Fast settings](v2/fast-role-settings.md)
- [Change the provider](v2/provider-handoff.md), [provider routing](v2/provider-routing.md), [refusals](v2/provider-model-evidence.md)
- Limits: [time limits](v2/execution-budgets.md), [worker time limit](v2/worker-execution-budget.md), [quota in the top bar](v2/top-resource-provider-quotas.md), [quota from Claude sessions](v2/passive-provider-quota.md), [host load](v2/resource-health.md)
- Workers: [tasks](v2/worker-tasks.md), [commands in a workspace](v2/workspace-exec.md), [trusted commands](v2/workspace-exec-trusted.md)
- Tools: [read data](v2/capability-read.md), [run a capability](v2/capability-dispatch.md), [managed tools](v2/managed-capability-ingress.md), [desktop tools](v2/managed-desk-capability.md), [control a desktop](v2/native-desktop-control.md)

## How Core behaves

- [Live updates in the browser](v2/live-channel.md), [where a message came from](v2/message-authentication-provenance.md)
- [Stop and waiting messages](v2/stop-held-inputs.md), [remove a waiting message](v2/owner-input-retirement.md)
- [Retry a start](v2/window-intent-retries.md), [end of a turn](v2/work-turn-dispositions.md), [next task after a goal step](v2/goal-completion-recovery.md)

## Checks

- [Workflow rules](ci-workflow-policy.md), [dependency advisories](dependency-advisory-policy.md), [browser checks](v2/ci-headless-rendering.md)

Documents about moving from the first version are not listed. They leave with it.
