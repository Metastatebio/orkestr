# Manager stall sampler

A read-only recorder for short stalls of the V2 provider manager, the
single-threaded Python control loop in `orkestr-v2-pilot`. When a stall
happens, every Deep window's managed RPC misses its 5 s deadline at once
(journal: `owned_managed_rpc ... outcome=Deadline`).

What it does:

- Every 200 ms it samples the manager process:
  - each thread's state, `wchan`, current syscall and, in D state, its kernel stack;
  - CPU time;
  - `schedstat` run and runqueue-wait time;
  - host load and CPU/IO pressure.
- Once a second it measures a 4 KiB write+fsync on the Core/manager state filesystem. The probe file is `/srv/orkestr-recovery/.manager-stall-fsync-probe`.
- When the pilot journal shows a Deadline or Unavailable line, it writes the last 40 s of samples to `/var/log/orkestr-manager-stall/<utc>.json`.

No py-spy, perf or other installs, and nothing is written into release or
state directories except the probe file. The dump tells the cause apart:
runnable with a long runqueue wait means CPU, `clock_nanosleep`/`poll` means
a wait inside the loop, and D state with a `jbd2`/fsync stack means IO.

## Install (pinned copy)

Install from a merged commit of this repo, never from a scratch folder:

```sh
sudo install -d -m 0755 /usr/local/libexec/orkestr-diagnostics
git -C <checkout> show <commit>:ops/diagnostics/manager-stall-sampler/manager_stall_sampler.py \
  | sudo install -m 0644 /dev/stdin /usr/local/libexec/orkestr-diagnostics/manager_stall_sampler.py
echo '<commit>' | sudo tee /usr/local/libexec/orkestr-diagnostics/manager_stall_sampler.commit
```

## Start (transient unit, stops itself after 24 h)

```sh
sudo systemd-run --unit=orkestr-manager-stall-sampler \
  --description="Read-only V2 manager stall recorder (diagnostic, 24h)" \
  -p CPUWeight=20 -p Nice=10 -p RuntimeMaxSec=86400 \
  /usr/bin/python3 -I -S -B /usr/local/libexec/orkestr-diagnostics/manager_stall_sampler.py
```

## Stop and clean up

```sh
sudo systemctl stop orkestr-manager-stall-sampler
sudo rm -f /srv/orkestr-recovery/.manager-stall-fsync-probe
```

Dumps stay in `/var/log/orkestr-manager-stall/` until you remove them.

## Read a dump

```sh
sudo python3 -I -S -B -c '
import json,sys; d=json.load(open(sys.argv[1])); print(d["trigger"])
for s in d["samples"]:
    print(s["t"], s.get("state"), s.get("wait_ns"), s.get("fsync_ms"),
          [(t["state"], t["wchan"], t["syscall"]) for t in s["tasks"]][:2])
' /var/log/orkestr-manager-stall/<utc>.json
```

Settings can be overridden through the environment: `ORKESTR_STALL_OUT`,
`ORKESTR_STALL_PROBE` and `ORKESTR_STALL_UNIT`.
