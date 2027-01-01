# Phone app

The phone app uses the routes of the website. `GET /api/v2/health` lists
`app_session_v1` when Core has what this page describes.

## Sign-in

The app sends the owner's name and password to `POST /api/v2/browser/session`
with `"app": true`. Its session is a remembered device: it is in the list of
signed-in devices (`GET /api/v2/browser/devices`), and ending it there signs the
app out at once. It lasts 400 days from its last use and has no other end.
It may do what the website can, so an answer from the app takes the same route
and the same checks: `request.respond` for one numbered question at the revision
that was shown, once per `command_id`.

## Chats

`GET /api/v2/chats/{id}/messages` gives the newest messages, `after=ID` those
behind one, and `before=ID` those in front of it, oldest first. With `before`,
`hasMore` means that there are older ones.

`GET /api/v2/task-center/today` also has `finished`: the last 50 tasks that chats
completed in the past 24 hours, without Core's own.

## Pushes

`PUT /api/v2/app/push` with `{"token": "…", "sandbox": false, "watch": false}`
turns pushes on for the device of the session, `DELETE` turns them off. Only a
new open question that work waits for makes a push. It never holds the question,
and questions that arrive within 15 seconds of each other (60 at most) make one.
Finished work and problems of the server make none.

Core needs Apple's push key in `apple-push.json` in its home folder (mode 0600:
`key_id`, `team_id`, `key`) and keeps the addresses in `app-push.json` beside it.
At the start it logs `app push: on`, or why it sends nothing.
