# Unfamiliar and changing sites

Ten synthetic read-only tasks cover independent service guides, policy pages,
program cards, schedules and reference lists. Each scored input changes both
the record and its presentation relative to training. Pages use the existing
isolated browser origin. No network resources or accounts are required.

The shared harness supplies scheduling, verification, the model-free browser
reference, and callback runs with empty or restored workflow state. The baseline uses field-label
patterns supplied in the casebook. Both fixture editions take the static
observation path and send the visible document to the answer callback. Model
arms receive the prompt, URL and field names, with the casebook and expected
answers kept on the verifier side.

The static observation path sends the current page to the same answer callback
in both schedules and never applies a learned hint. The report marks the
learned-memory comparison as **unmeasured**, including when restored snapshot
hashes verify. The measured model callback path was **no-go** against the
model-free reference in the initial run. That result applies to static
callbacks. The report's `static_callback_comparison` compares the model-free
reference and the empty-state callback runs.

```sh
export PYTHONDONTWRITEBYTECODE=1
python3 -I -S -B acceptance/web-surfer/unknown/run.py plan
python3 -I -S -B acceptance/web-surfer/unknown/run.py plan --training
python3 -I -S -B acceptance/web-surfer/unknown/run.py baseline \
  --playwright ../dependencies/package --output ../unknown-baseline.jsonl
python3 -I -S -B acceptance/web-surfer/unknown/run.py callbacks \
  --engine ../dependencies/engine --vendor ../dependencies/package \
  --chrome-dir ../dependencies/chrome --scratch ../scratch \
  --smoke repair-desk --no-model
```

Run `run.py callbacks` with the arguments documented by the callback harness
for the full comparison. Report verified completion, latency and usage by arm
along with the applied source pins. Keep the known-site and unfamiliar-site
reports separate since the suite fingerprints differ.
