# Unfamiliar and changing sites

Ten synthetic read-only tasks cover independent service guides, policy pages,
program cards, schedules and reference lists. Each scored input changes both
the record and its presentation relative to training. Pages use the existing
isolated browser origin. No network resources or accounts are required.

The shared harness in Product #105 supplies scheduling, verification and the
model-free browser reference. Product #106 supplies the cold and warm callback
arms. Apply those harnesses to the same scratch checkout before running this
suite. The baseline uses field-label patterns supplied in the casebook. Model
arms receive the prompt, URL and field names, with the casebook and expected
answers kept on the verifier side.

```sh
export PYTHONDONTWRITEBYTECODE=1
python3 -I -S -B acceptance/web-surfer/unknown/run.py plan
python3 -I -S -B acceptance/web-surfer/unknown/run.py plan --training
python3 -I -S -B acceptance/web-surfer/unknown/run.py baseline \
  --playwright ../dependencies/package --output ../unknown-baseline.jsonl
```

Run `run.py callbacks` with the arguments documented by the callback harness
for the full comparison. Report verified completion, latency and usage by arm
along with the applied source pins. Keep the known-site and unfamiliar-site
reports separate since the suite fingerprints differ.
