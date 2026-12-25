---
name: orkestr-desktop
description: Use when an Orkestr user sends /desktop or /browser, or asks to see or operate a desk from a phone or computer.
---

# Orkestr desks

A desk is a remote browser that chats and the owner share.

1. List the desks this chat may use. The chat's desktop grant is read from
   `ORKESTR_V2_DESKTOP_GRANT`:

   ```bash
   orkestr whereiam --v2-url <Core origin> --conversation <this chat's UUID>
   ```

2. Take the desk the user named, or else the one this chat works on. Never use
   a desk that is not in the list.
3. Send the link `<Orkestr address>/desk/<slug>`. It works on phones and
   computers. The owner signs in on that page when needed. There is no code to
   copy and nothing to approve in the chat.
4. To work on a desk yourself, run the tool under a lease, which ends with it:

   ```bash
   orkestr desk --v2-url <Core origin> --conversation <this chat's UUID> \
     hold <slug> --ttl-ms <milliseconds> -- <command>
   ```

   When the desk is busy or handed to the owner, say so and stop. Do not try
   to take it.

Never read browser profiles, cookies, tokens or stored secrets.
