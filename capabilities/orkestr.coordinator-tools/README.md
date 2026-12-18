# orkestr.coordinator-tools

Read latest windows and enabled timers with `inspect windows CONVERSATION...`
or `inspect enabled-timers NAMESPACE...`. Inspect one invocation chat with
`inspect execution CONVERSATION [--run-id RUN]`,
`inspect held-inputs CONVERSATION [--after CURSOR] [--limit N]` or
`inspect accepted-results CONVERSATION [--after CURSOR | --resume TOKEN] [--limit N]`.
Pass an accepted-results page's `resume_cursor` to `--resume` with the original
limit to continue a sparse scan.

Use `inspect timer NAMESPACE` for a timer in that chat.
`read-result --conversation CONVERSATION --payload PAYLOAD` uses a separate
permission to return the accepted result text. An incomplete response has
`incomplete: true` and omits the text.

Core access requires the attested local socket and invocation read credential. The package is proposed and defaults to deny.

[Host parity and required interfaces](../source-maps/w1-11e.md)
