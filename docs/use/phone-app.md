# Phone app

The phone app uses the routes of the website. `GET /api/v2/health` lists
`app_session_v1` when Core has what this page describes.

## Sign-in

`app_connect_v1` in the health answer. The app never sees the password:

1. It makes a secret (PKCE) and opens `GET /api/v2/app/connect?challenge=…&state=…`
   in the browser's sign-in window. A host can keep this page behind its own gate.
2. The page names the account. The owner taps "Connect this iPhone"; a browser
   that is not signed in asks for name and password first.
3. The browser returns to `com.orkestr.hush:/connected?code=…&state=…`. The code
   works once, for 60 seconds, with the app's secret, and only while the session
   that approved it lives. Core keeps its hash in memory; a restart forgets it.
4. `POST /api/v2/app/session` with `{"code": "…", "verifier": "…"}` gives the
   session cookie and the CSRF token. Every wrong try gets the same answer.

For the Watch, the signed-in iPhone asks `POST /api/v2/app/codes` with the
`challenge` that the Watch made; the Watch exchanges the code itself. An iPhone has
one Watch, which ends with it.

The session is a remembered device: it is in the list of signed-in devices
(`GET /api/v2/browser/devices`), and ending it there signs the app out at once. It
lasts 90 days from its last use and has no other end. It may do what the website can.

### Behind a gate

Where a proxy lets only signed-in browsers reach `/api/v2`, two things let the app in:

- `POST /api/v2/app/session` passes without the gate.
- For requests with the header `X-Orkestr-App: 1` the proxy first asks
  `GET /api/v2/app/gate`, with the request's cookie, `X-Forwarded-Method` and
  `X-Forwarded-Uri` (Caddy: `forward_auth`), and passes only what gets a 2xx answer.
  Core says yes for a live session of the app on one of the app's routes. The header
  itself proves nothing. Only its 401 (`app_session_ended`) means that the session is over.

## Answers and dictated words

A button or a typed answer takes the website's route and its checks:
`POST /api/v2/ledger/commands` with `request.respond` for one numbered question at
the revision that was shown. Sending the same `command_id` again gives the first
receipt. A second answer, or one to a question that has changed since, also comes
back as HTTP success, but with `"applied": false`. The app must read that.

`"owner_input_source": "web_composer"` on a message says that the owner typed it,
and such a message can approve something. So words from the app's own microphone:

- go to the chat as a message without `owner_input_source` and without the header
  `Sec-Fetch-Site: same-origin`, which Core would take for the same mark;
- stay dictated when the owner edits them afterwards;
- never go through `request.respond`.

## Chats

`GET /api/v2/chats/{id}/messages` gives the newest messages, `after=ID` those
behind one, and `before=ID` those in front of it, oldest first. With `before`,
`hasMore` means that there are older ones.

`GET /api/v2/task-center/today` also has `finished`: the last 50 tasks that chats
completed in the past 24 hours, without Core's own.

## Pushes

`PUT /api/v2/app/push` with `{"token": "…", "sandbox": false, "watch": false}`
turns pushes on for the device of the session, `DELETE` turns them off. Only a
new open question to the owner that work waits for makes a push. It never holds the question,
and questions that arrive within 15 seconds of each other (60 at most) make one.
Finished work and problems of the server make none.

Core needs Apple's push key in `apple-push.json` in its home folder (mode 0600:
`key_id`, `team_id`, `key`) and keeps the addresses in `app-push.json` beside it.
At the start it logs `app push: on`, or why it sends nothing. Only a device that
was connected as above can register; the address of a signed-out device is
deleted within seconds, also without a key.
