# Docs

New here? Start with [Set up with Docker](install/docker.md).
Want to change code? Read [Contributing](../.github/CONTRIBUTING.md).
What is planned: [task list, goals, automation](roadmap.md).

## Install and run

- [Set up with Docker](install/docker.md), [Docker helper](install/docker-helper.md)
- [Install without Docker](install/without-docker.md)
- [Open it at another address](install/public-address.md), [listen inside a container](install/container-bind.md)
- [Install as an app on your device](install/installable-web-app.md)
- [Owner password and service credentials](install/owner-password.md)

## Use it

- Chats: [sidebar](use/conversation-sidebar.md), [settings and desktops of a chat](use/conversation-resources.md), [posts](use/conversation-posts.md)
- Goals and tasks: [task ledger](use/task-ledger.md), [where the work of a chat is shown](use/work-of-a-chat.md), [questions to you](use/questions.md)
- Timers: [calendar timers](use/calendar-timers.md), [timers an agent sets](use/agent-timers.md), [timers in the web app](use/timers-in-the-web-app.md), [how a timer runs](use/how-a-timer-runs.md)
- Files: [files panel](use/workspace-files.md), [viewer](use/file-viewer.md), [folder on your computer](use/local-files.md), [encrypted uploads](use/encrypted-uploads.md), [encryption at rest](use/attachment-encryption.md)
- Logins: [credentials](use/credentials.md), [vault](use/vault.md)
- [Inbox and alerts](use/inbox-and-alerts.md), [phone app](use/phone-app.md), [apps page](use/apps-page.md), [sites](use/sites.md)

## WhatsApp

- [New chat](whatsapp/new-chat.md), [goals and tasks](whatsapp/goals-and-tasks.md), [read receipts and "typing"](whatsapp/read-receipts.md)
- How it works: [contract](whatsapp/contract.md), [incoming](whatsapp/incoming.md), [outgoing](whatsapp/outgoing.md), [how messages look](whatsapp/how-messages-look.md), [who serves an account](whatsapp/route.md)

## Agents and providers

- [One agent per chat](agents/one-agent-per-chat.md), [parallel turns](agents/parallel-turns.md), [what an agent knows about current work](agents/agent-work-context.md)
- [Claude in a chat](agents/claude-in-a-chat.md), [how Core reads the Claude CLI](agents/claude-installed-cli.md), [start a fresh Claude session](agents/fresh-claude-session.md), [Codex Fast settings](agents/fast-role-settings.md)
- [Change the provider](agents/change-the-provider.md), [provider routing](agents/provider-routing.md), [refusals](agents/refusals.md)
- Limits: [time limits](agents/time-limits.md), [quota in the top bar](agents/quota-in-the-top-bar.md), [quota from Claude sessions](agents/quota-from-claude.md), [host load](agents/host-load.md)
- [Host full access and project folders](agents/host-full-access.md)
- Tools: [managed tools](agents/managed-tools.md), [desktop tools](agents/desktop-tools.md), [control a desktop](agents/control-a-desktop.md), [files handed to an agent](agents/attachment-exports.md)

## How Core behaves

- [Live updates in the browser](core/live-updates.md), [where a message came from](core/message-origin.md)
- [Stop and waiting messages](core/stop-held-inputs.md), [remove a waiting message](core/remove-a-waiting-message.md)
- [Retry a start](core/retry-a-start.md), [end of a turn](core/end-of-a-turn.md), [next task after a goal step](core/next-task-after-a-goal-step.md)

## Checks

- [Workflow rules](development/workflow-rules.md), [dependency advisories](development/dependency-advisories.md), [browser checks](development/browser-checks.md)
