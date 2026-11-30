# minion

Sets machine settings for a measurement, puts the originals back (also after a crash), runs a
command between meter reads, and runs whole queues of them. Design: [MINION.md](../docs/MINION.md).
All times are UTC ([the rule](../docs/DESIGN.md#principles)); log lines start with the UTC time.

It handles eight settings, written in this order:

| setting | files | values |
|---|---|---|
| `cpu.governor` | `cpufreq/policy*/scaling_governor` | from `scaling_available_governors` |
| `cpu.epp` | `cpufreq/policy*/energy_performance_preference` | from `energy_performance_available_preferences`, but not `default` (never read back) |
| `cpu.turbo` | `intel_pstate/no_turbo` (skipped if absent) | `0`, `1` |
| `cpu.freq` | `cpufreq/policy*/scaling_{min,max}_freq`, as objects `policy0/min` and `policy0/max` | kHz within `cpuinfo_{min,max}_freq` |
| `cpu.idle.disable` | `cpu*/cpuidle/state*/disable` | `0`, `1` |
| `cpu.uncore` | `intel_uncore_frequency/*/{min,max}_freq_khz` of `package_NN_die_NN` and the TPMI domains `uncoreNN`, as objects `package_00_die_00/min`, `uncore03/max` | kHz in steps of 100 MHz, within `initial_{min,max}_freq_khz` |
| `rapl.limit` | `class/powercap/intel-rapl:N/constraint_0_{power_limit_uw,time_window_us}`, the long-term limit of each zone named `package-N`, as objects `package-0/power` (µW) and `package-0/window` (µs) | power up to `constraint_0_max_power_uw` (the TDP); any window |
| `gpu` | through `/usr/bin/nvidia-smi` (`-pl`, `-lgc`, `-rgc`), as objects `gpu0/power` (W) and `gpu0/clocks` (the locked graphics clock) | power as nvidia-smi shows it (`72.00`) within `power.{min,max}_limit`; clocks `default` (unlocked) or MHz within the supported graphics clocks |

Paths are under `/sys/devices/system/cpu` unless they say otherwise. The psys (platform) RAPL
zone, subzones and the MMIO copies are never objects: their limits cover more than one package.
The uncore objects need the `intel_uncore_frequency` (or `_tpmi`) module loaded; minion loads no
modules.

What the kernel would refuse or override is refused up front:
- `cpu.freq` keeps min ≤ max per policy: a profile that would leave min above max is refused, and
  min and max are written, and restored, in the order that keeps min ≤ max at every step
  (cpufreq clamps a max below min but keeps the min request).
- With intel_pstate or amd-pstate in active mode, the `performance` governor holds EPP at
  `performance` and refuses other values (`EBUSY`): a profile that asks for another one there is
  refused, and a queue holds EPP at `performance` for such a profile when another profile sets it.
- Turning turbo off clamps the max frequency (intel_pstate), so a profile with `no_turbo` 1 fails
  its read-back if another profile sets a higher `cpu.freq` max: set `cpu.freq` in it too.
- `cpu.uncore` keeps min ≤ max per entry like `cpu.freq`, and writes package entries before the
  domains, both ways. With TPMI a package entry's value goes to every domain of that package, and
  a domain can't go beyond its package's last written value: a profile's package value counts as
  its domains' too (queue.json's resolved profiles list them), and a restore that changes any
  uncore value writes every saved one again, packages first, so the domains end where they were.
- RAPL rounds a power limit to its power unit (often 1/8 W) and a window to its own steps
  (2^Y·(1+F/4) time units), so a value it doesn't take exactly fails the read-back: use values a
  snapshot shows. A limit the BIOS locked fails its write (`EACCES`).
- `gpu` objects need persistence mode on (as nvidia-persistenced keeps it): without it the
  driver drops the limit when its last client exits. No query shows locked clocks, so
  `gpuN/clocks` always reads `default`; minion takes them as it last set them, and restore
  unlocks them (`-rgc`), which is exact only if they were unlocked before. Every snapshot on a
  host with `/usr/bin/nvidia-smi` runs it once, as the user before and after each run (outside
  the window).

## Usage

With gru, run these on a host as `gru minion <verb> --host X`:

```sh
minion snapshot                    # current settings as JSON; edit it down to a profile
minion restore                     # put back what a dead queue left applied
minion queue q.json                # a whole queue (below); with gru, as a gru run task
minion run [--out F] -- <cmd...>   # one command between meter reads (below)
minion reap                        # kill what the workloads of a dead queue left running
```

`restore` does nothing while a queue holds the queue lock: that queue restores at its end.

A profile has the same shape as a snapshot and lists only the objects to change:

```json
{"cpu.governor": {"policy0": "performance"}, "cpu.idle.disable": {"cpu0/state2": "1"}}
```

Every value is checked before anything is written: unknown settings, objects or values are
refused, and so is what the kernel would refuse or override (above).

## Root

Only `minion serve` writes settings, as root: one per queue (or per `restore`), started as
`sudo -n /usr/local/lib/gru/<its own file name> serve`, which `gru setup` allows
([GRU.md](../docs/GRU.md#root)). serve takes requests only from its pipe: after a first line
that says it runs, lines `apply PROFILE` and `restore`, each answered by `ok TEXT` or `error TEXT`.
It reads only the pipe, `/sys` and the journal, and writes only `/sys` and the journal in
`/var/lib/minion` (0711: anyone can see whether `journal.jsonl` exists, so whether a journal is
open, but can't list or read it). For GPU objects it runs `/usr/bin/nvidia-smi`, only if root
owns it and nobody else can write it, in `/` with an empty environment, with numbers checked
against the GPU's own limits; it kills that nvidia-smi, and nothing else, if it takes over 30 s. It takes the journal lock at its first request and holds it to
its end; when the pipe closes (its queue ended or died, also by `kill -9`) it restores and exits. Between requests it blocks on the pipe, so it never wakes during
a run, and it never kills anything. sudo runs in its own process group, so a stop signal to the
queue doesn't reach serve.

A queue that changes settings starts serve before it takes the queue lock, so without the setup
it stops before touching anything, with exit 77 and "minion needs root on <host>: run `gru setup
--host <host>` once in a terminal". A queue that changes nothing needs no root and no sudo, unless
a journal is open: then, once it holds the lock, it restores through serve first, or without the
setup stops with exit 77 and "a previous queue left settings applied on <host>: run `gru minion
restore --host <host>`".

## Run

`minion run [--out run.json] -- <cmd...>` runs the command as the user (refused as root) and reads
the meters right before it starts and right after it exits: no timer and no polling in between,
the runner just waits in `waitpid`. Meters are plugins and nest: the start reads them last to
first and the end first to last, so `time` is innermost and the noise record outermost. run.json
is created before the command starts and never overwritten. It holds:

| key | value |
|---|---|
| `cmd`, `exit`, `signal` | the command and how it ended |
| `meters.time` | at each edge `CLOCK_MONOTONIC` and `CLOCK_REALTIME` in ns, read back to back, the realtime also as `*_utc`; the duration in seconds from the monotonic clock |
| `meters.rapl` | per zone: the counters, the range, joules and mean watts, corrected for one counter wrap. Zones whose `energy_uj` can't be read (root-only by default) are listed as `unreadable`. If none can be read and the kernel has the power PMU (`bus/event_source/devices/power`), the meter counts its energy events through `perf_event_open` instead: one counter per event on each CPU of the PMU's `cpumask` (one per package), opened once and read once at each edge. Their zones, such as `power/energy-pkg/cpu0`, hold the count at each edge, the `scale` (joules per count), joules and mean watts. perf's counts have 64 bits and don't wrap, but while they are open the kernel keeps a timer per package ([RESEARCH.md](../docs/RESEARCH.md#2-linux-mechanisms)). This needs `perf_event_paranoid` 0 or less, or `CAP_PERFMON`; otherwise `perf_error` says why. A zone's joules are left out, with a warning, when the run was long enough to wrap its counter twice at its highest power limit, or when it has no power limit. |
| `meters.noise` | what else ran (below) |
| `meters.cmd` | the `start` and `end` numbers of a `cmd` meter and their `delta` (queue only) |
| `state` | the settings snapshot `before` and `after` |
| `drift` | whether they differ |

The command stays in the runner's process group, so Ctrl-C reaches it, and what it leaves running
is left alone (a queue kills it).

`meters.noise`, always there, records what else ran, read just outside each edge: per CPU, the
change of each `/proc/interrupts` and `/proc/softirqs` row that changed; the change of `ctxt` in
`/proc/stat`; the CPU time (`cpu.stat` `usage_usec`) of each cgroup beside the runner's, i.e. the
other children of the root and of each cgroup above the runner's, such as other users' slices
(`cgroups_usec`); and at both edges the users with a logind session and the load average.

## Queue

`minion queue q.json` runs a whole queue as the user, in the foreground, and puts the settings
back at the end:

```json
{
  "name": "turbo-cost",
  "profiles": {
    "factory": {},
    "stable": {"cpu.governor": {"policy0": "performance"}, "cpu.turbo": {"no_turbo": "1"}}
  },
  "workloads": {"ep": {"cmd": ["bin/ep.C.x"]}, "idle": {"cmd": ["sleep", "60"]}},
  "reps": 30,
  "seed": 7,
  "settle_s": 1,
  "meters": ["time", "rapl"],
  "out": "results/energy",
  "notify": {"cmd": ["sh", "-c", "\"$GRU_AGENT\" _agent notify --config \"$GRU_NOTIFY\" --subject \"$MINION_EVENT $MINION_QUEUE\" --body \"$MINION_DETAIL\""]}
}
```

| key | default | meaning |
|---|---|---|
| `name` | | up to 64 letters, digits, `.`, `_` and `-`, not starting with `.` |
| `profiles`, `workloads` | | name → profile; name → `{"cmd": [...]}` |
| `reps` | | rounds |
| `seed` | from the clock | for the shuffle |
| `settle_s` | 1 | pause before each run |
| `meters` | `["time", "rapl"]` | `time` is always read; `{"cmd": [...], "timeout_s": 10}` adds a `cmd` meter |
| `out` | | results dir, relative to the current dir |
| `notify` | | `{"cmd": [...]}`, run for each event (below) |
| `thermal` | off | `{"band_c": 2, "timeout_s": 600}` turns on the thermal wait (those are the defaults) |

Unknown keys, settings, objects, values and meters are refused before anything runs.

Workloads, `cmd` meters and `notify` commands all run **like a workload**: stdin from `/dev/null`,
in their own process group, killed if the runner dies (`PR_SET_PDEATHSIG`) and marked for reap.

- **Plan.** `reps` rounds; each round runs every (profile, workload) pair once, in an order
  shuffled by Fisher-Yates with splitmix64 from the seed. The whole plan goes to plan.json first.
- **Profiles.** A profile lists only what it changes. Each one is resolved over the settings at
  the start: every object that any profile sets is held at this profile's value, or else at its
  start value, so a run never inherits the settings of the run before it. A profile is applied
  (through serve) only when the machine is not already in it.
- **Queue lock.** A blocking `flock` on `/run/lock/minion.lock` (world-writable, gone at
  reboot), held to the end. A second queue logs the holder's id and sleeps in the kernel until
  the lock is free, then runs. Where `/run/lock` is root's and 0755 (Fedora, RHEL, Amazon Linux),
  root creates the file at boot, e.g. with the tmpfiles.d line
  `f /run/lock/minion.lock 0666 root root -`; until then a queue stops with that hint. The lock is
  opened with `O_NONBLOCK` and `O_NOFOLLOW`, and anything but a regular file is refused, so a FIFO
  or symlink put in its place can't block or redirect a queue.
- **Start.** In this order: take the lock; choose the queue id (`<name>-<UTC time>`, or with `-2`,
  `-3`, ... if a queue of that name started in the same second) and write it into the lock; reap
  the leftover workloads of a queue that died; restore a leftover journal (through serve, every
  time).
- **Runs.** Each run: apply if needed, settle, then run the workload with `run`'s meters, its
  stdout and stderr to files. Right after the end meter read, whatever the workload left running
  in its group is killed (`leftovers` in run.json, and a warning). A run whose settings changed
  during it or differ from its profile is flagged `drift`, and the next run applies its profile
  again. A failing workload is recorded and the queue goes on.
- **`cmd` meter.** A command that prints `name number` lines, for numbers minion can't read
  itself. It runs at each edge, outside `time` and `rapl` and inside the noise record; its group
  is killed when it exits, or after its `timeout_s`. A bad line, a failure or a timeout fails the
  run (at the start edge, before the workload starts).
- **Thermal wait.** Before its first apply the queue reads every hwmon temperature
  (`class/hwmon/hwmon*/temp*_input`) as the baseline. After each settle it waits, checking once a
  second, until every temperature is at most `band_c` above its baseline, up to `timeout_s`; then
  the run starts anyway and `thermal_timeout` is sent. run.json gets `thermal`: the baseline, the
  temperatures at the start, the seconds waited and the sensors still too hot. A stop signal ends
  the wait. One baseline serves every profile, so a profile that idles hotter than `band_c` above
  the start waits for the timeout before each of its runs.
- **End.** At the end, or on SIGTERM, SIGINT or SIGHUP (which also stop the running workload or the
  settle), the queue restores the settings, then releases the lock. It exits 0 when every run
  succeeded and the restore worked, 128 + the signal when stopped, and 1 otherwise.

`minion reap` (as the user; refused as root) kills the leftover workloads of a queue that died:
each workload has `MINION_WORKLOAD=<lock> <queue id>` in its environment, and so do its children,
so reap kills the user's processes that name this lock and a queue other than the one holding it.
Root never kills anything: the lock file is world-writable. A workload that clears its environment
escapes reap; the cgroup of the isolation phase will close that.

Each queue writes to a new directory, `<out>/<name>-<YYYYMMDDTHHMMSSZ>/`:

```
queue.json    the queue as given; the resolved seed, settle, meters and profiles; the settings
              at the start; the queue's start on both clocks (`time`; its end is the
              queue_done event); the runner's version (gru's), lock and whether it used serve;
              the GRU_* variables (job id, task, host)
plan.json     the seed and every run: id, round, position, workload, profile
events.jsonl  one line per event: event, time, time_utc, queue, run, status, detail
runs/0001-ep-stable-r01/
  run.json    as for `run`, plus leftovers, thermal, the queue, run id, round, position,
              workload and profile (or `error` if the run couldn't start)
  stdout, stderr
```

### Events

Each event is appended to events.jsonl and logged. Then, and only between runs, `notify.cmd` runs
once with the event in `MINION_EVENT`, `MINION_QUEUE`, `MINION_RUN`, `MINION_STATUS` and
`MINION_DETAIL`. Its group is killed when it exits, or after 30 s. A failing or killed notify
command is logged and never changes the queue's outcome.

| event | status | detail |
|---|---|---|
| `queue_started` | | the number of runs, and the wait for the lock |
| `run_done`, `run_failed` | `exit N`, `signal N` or `error` | seconds, or the error |
| `drift` | | the settings changed or differ from profile P |
| `thermal_timeout` | | the sensors still above the start + `band_c`, after how long |
| `restore_ok`, `restore_failed` | `ok`, `failed` | leftover journal or end of queue; what was kept, or the error |
| `queue_done` | `ok`, `failed`, `stopped` | runs done and failed, and why it stopped |

### With gru

The queue runs as one detached gru job, so `gru ps`, `attach`, `kill` and the log apply to
it. In the project's `.gru.json` (or its template):

```json
{
  "tasks": {"energy": "\"$GRU_MINION\" queue $GRU_ARGS"},
  "always": ["\"$GRU_MINION\" reap"]
}
```

```sh
gru setup --host X                  # once per host and build, in a terminal
gru run energy --arg q.json --detach
```

`gru kill` sends SIGTERM: the queue stops its workload and restores. If the runner dies without
restoring (`kill -9`, a crash), its workload and notify die with it, its serve restores, and the
`always` hook reaps their children. If another queue was waiting and took the lock first, that
queue reaps before its first run, and the hook leaves it alone.

## Journal

`journal.jsonl` in the state dir, one fsynced JSON line per step: `saved` (the full original
state, written once), `apply` (the intent), `applied` (the read-back) and `restored`, each with
`time` (epoch seconds) and `time_utc`. In `applied`, an object the profile doesn't set that someone
else changed since the last apply keeps its earlier value, so restore keeps theirs. After
`restored` the journal moves to `done/<YYYYMMDDTHHMMSS.nnnnnnnnnZ>.jsonl`. `restore` puts back
every saved value except objects that differ from both the saved and the last applied value:
someone else changed those, so they are kept and reported. After a crash between `apply` and
`applied`, every object is restored. Restoring twice is harmless. What can't be read back (locked
GPU clocks) counts as the last `applied` line has it, or as changed after such a crash, so restore
unlocks it.

## Test

`make test` runs `cargo test` (on a fake sysfs and powercap tree; one test reads the real /sys) and
clippy. `--sysfs DIR`, `--state-dir DIR`, `--lock FILE` and `--lib DIR` (where the root copies
are) point minion at a test tree; they are refused as root, and serve gets them too. nvidia-smi
is `usr/bin/nvidia-smi` beside the sysfs root (`/usr/bin/nvidia-smi` for `/sys`), so a test tree
gets [test/nvidia-smi](../test/nvidia-smi), a stand-in for the calls minion makes. The unit
tests run serve on a thread; `make e2e` runs it through a sudo stand-in.
