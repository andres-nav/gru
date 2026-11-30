use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::iter;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::ffi::{
    PR_SET_PDEATHSIG, SIGHUP, SIGINT, SIGKILL, SIGTERM, Timespec, getppid, kill, nanosleep, prctl,
    signal,
};
use crate::lock;
use crate::run::{self, Meter, STOP, WORKLOAD};
use crate::serve::{NEEDS_ROOT, Root};
use crate::settings::{self, State};
use crate::utc::{self, log, now_ns};
use crate::{Opts, VERSION};

#[rustfmt::skip]
const KEYS: [&str; 10] = ["name", "profiles", "workloads", "reps", "seed", "settle_s", "meters", "out", "notify", "thermal"];
const SETTLE: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_secs(1);
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(30);
const THERMAL_TIMEOUT: Duration = Duration::from_secs(600);

pub struct Queue {
    pub name: String,
    pub profiles: BTreeMap<String, State>,
    pub workloads: BTreeMap<String, Vec<String>>,
    pub reps: u64,
    pub seed: u64,
    pub settle: Duration,
    pub meters: Vec<Value>,
    pub out: PathBuf,
    pub notify: Vec<String>,
    pub thermal: Option<Thermal>,
}

/// Before each run, wait until every hwmon temperature is within band_c of
/// its value at the queue's start, up to timeout.
pub struct Thermal {
    pub band_c: f64,
    pub timeout: Duration,
}

pub struct Run {
    pub id: String,
    pub round: u64,
    pub position: usize,
    pub workload: String,
    pub profile: String,
}

/// Runs the queue in file to its end or to a signal, then restores the settings
/// and releases the queue lock. Returns the exit code.
pub fn run(o: &Opts, file: &Path) -> Result<u8, String> {
    let given: Value = fs::read(file)
        .and_then(|s| Ok(serde_json::from_slice(&s)?))
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let q = parse(&given)?;
    for (name, p) in &q.profiles {
        settings::validate(&o.sysfs, p).map_err(|e| format!("profile {name}: {e}"))?;
    }
    run::meters(&o.sysfs, &q.meters, "")?; // refuses bad meters before anything runs
    let plan = plan(&q);

    // A queue that changes settings needs root, checked before anything is
    // touched; one that doesn't needs it only to restore what a dead serve left.
    let sets = q.profiles.values().flatten().any(|(_, v)| !v.is_empty());
    let root = if sets { Root::start(o) } else { None };
    if sets && root.is_none() {
        return Ok(NEEDS_ROOT);
    }
    let (lock, waited) = lock::take(&o.lock)?;
    let left = !sets && o.state_dir.join("journal.jsonl").exists();
    let root = if left { Root::start(o) } else { root };
    if left && root.is_none() {
        let h = std::env::var("GRU_HOST_NAME").unwrap_or("<host>".into());
        log(format!(
            "a previous queue left settings applied on {h}: run `gru minion restore --host {h}`"
        ));
        return Ok(NEEDS_ROOT);
    }
    stop_on_signals();
    let started = run::clocks()?;
    let (id, dir) = new_dir(&q.out, &q.name)?;
    lock::name(&lock, &id)?;
    let meters = run::meters(&o.sysfs, &q.meters, &lock::mark(&o.lock, &id))?;
    let runs: Vec<_> = plan.iter().map(Run::json).collect();
    run::write_new(
        &dir.join("plan.json"),
        &json!({"seed": q.seed, "runs": runs}),
    )?;
    let events = File::create_new(dir.join("events.jsonl"))
        .map_err(|e| format!("create {}/events.jsonl: {e}", dir.display()))?;
    let mut r = Running {
        o,
        root,
        q: &q,
        dir,
        meters,
        events,
        id,
        ran: 0,
        failed: 0,
    };

    let result = r
        .start(&given, plan.len(), waited, &started)
        .and_then(|targets| r.runs(&plan, &targets));
    let restored = r.restore("end of queue");
    let sig = STOP.load(SeqCst);
    let (status, code) = match sig {
        0 if result.is_ok() && restored && r.failed == 0 => ("ok", 0),
        0 => ("failed", 1),
        _ => ("stopped", 128 + sig as u8),
    };
    let mut detail = format!("{} of {} runs, {} failed", r.ran, plan.len(), r.failed);
    if sig != 0 {
        detail += &format!("; stopped by signal {sig}");
    }
    if let Err(e) = result {
        detail += &format!("; {e}");
    }
    r.send("queue_done", "", status, &detail);
    Ok(code)
}

/// A queue that holds the queue lock, and its serve if it needs one.
struct Running<'a> {
    o: &'a Opts,
    root: Option<Root>,
    q: &'a Queue,
    dir: PathBuf,
    meters: Vec<Box<dyn Meter>>,
    events: File,
    id: String,
    ran: usize,
    failed: usize,
}

impl Running<'_> {
    /// Kills the leftover workloads of a queue that died and restores its journal,
    /// both after the queue named itself in the lock; then writes queue.json and
    /// returns each profile's target.
    fn start(
        &mut self,
        given: &Value,
        runs: usize,
        waited: Option<String>,
        started: &[u64],
    ) -> Result<BTreeMap<String, State>, String> {
        let reaped = lock::reap(&self.o.lock)?;
        if reaped > 0 {
            log(format!("killed {reaped} leftover workload processes"));
        }
        if !self.restore("leftover journal") {
            return Err("the leftover journal could not be restored".into());
        }
        let start = settings::snapshot(&self.o.sysfs)?;
        let targets = resolve(&self.o.sysfs, &self.q.profiles, &start);
        let gru: Map<_, _> = std::env::vars()
            .filter(|(k, _)| k.starts_with("GRU_"))
            .filter(|(k, _)| !["PASS", "SECRET", "TOKEN"].iter().any(|w| k.contains(w)))
            .map(|(k, v)| (k, json!(v)))
            .collect();
        let queue = json!({
            "given": given,
            "resolved": {
                "seed": self.q.seed, "settle_s": self.q.settle.as_secs_f64(),
                "meters": self.q.meters, "profiles": targets,
            },
            "start": start,
            "time": run::edges(&[("start", started)]),
            "runner": {
                "version": VERSION, "lock": self.o.lock, "serve": self.root.is_some(),
            },
            "gru": gru,
        });
        run::write_new(&self.dir.join("queue.json"), &queue)?;
        let waited = waited.map_or(String::new(), |w| format!("; {w}"));
        self.send("queue_started", "", "", &format!("{runs} runs{waited}"));
        Ok(targets)
    }

    /// Runs the plan in order, applying a run's profile only when the machine is
    /// not already in it. Stops early on a signal or an error.
    fn runs(&mut self, plan: &[Run], targets: &BTreeMap<String, State>) -> Result<(), String> {
        let mut current = None;
        let baseline = self
            .q
            .thermal
            .as_ref()
            .map(|_| temps(&self.o.sysfs))
            .unwrap_or_default();
        for r in plan {
            if stopped() {
                break;
            }
            let target = &targets[&r.profile];
            if current != Some(&r.profile)
                && let Some(root) = &mut self.root
            {
                root.ask(&format!("apply {}", json!(target)))
                    .map_err(|e| format!("apply {}: {e}", r.profile))?;
                current = Some(&r.profile);
            }
            pause(self.q.settle);
            let thermal = self.cool(&r.id, &baseline);
            if stopped() {
                break;
            }
            if self.one(r, target, thermal)? {
                current = None;
            }
        }
        Ok(())
    }

    /// Runs r and writes its run.json. A failing workload is recorded, not an
    /// error. Returns whether the settings drifted from target.
    fn one(&mut self, r: &Run, target: &State, thermal: Value) -> Result<bool, String> {
        let dir = self.dir.join("runs").join(&r.id);
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let out = |name: &str| {
            File::create_new(dir.join(name)).map_err(|e| format!("{}/{name}: {e}", dir.display()))
        };
        let (prog, args) = self.q.workloads[&r.workload].split_first().unwrap();
        let mut cmd = workload(prog, args, &lock::mark(&self.o.lock, &self.id));
        cmd.stdout(out("stdout")?).stderr(out("stderr")?);

        let (mut rec, status) = match run::measure(&self.o.sysfs, &self.meters, cmd) {
            Ok((rec, status)) => (rec, Ok(status)),
            Err(e) => (json!({"error": e}), Err(e)),
        };
        let drift =
            status.is_ok() && (rec["drift"] == true || !matches(&rec["state"]["after"], target));
        if status.is_ok() {
            rec["drift"] = json!(drift);
        }
        rec["queue"] = json!(self.id);
        for (k, v) in r.json().as_object().unwrap() {
            rec[k.as_str()] = v.clone();
        }
        if !thermal.is_null() {
            rec["thermal"] = thermal;
        }
        run::write_new(&dir.join("run.json"), &rec)?;

        self.ran += 1;
        let secs = format!(
            "{:.3} s",
            rec["meters"]["time"]["seconds"].as_f64().unwrap_or(0.0)
        );
        let (event, status, detail) = match status {
            Ok(s) if s.success() => ("run_done", exit_text(s), secs),
            Ok(s) => ("run_failed", exit_text(s), secs),
            Err(e) => ("run_failed", "error".into(), e),
        };
        self.failed += usize::from(event == "run_failed");
        self.send(event, &r.id, &status, &detail);
        if drift {
            let why = format!("the settings changed or differ from profile {}", r.profile);
            self.send("drift", &r.id, "", &why);
        }
        Ok(drift)
    }

    /// Waits, checking once a second, until every hwmon temperature is within
    /// the band of its baseline, or the timeout; then sends thermal_timeout.
    /// Returns the record for run.json, or null without a thermal wait.
    fn cool(&mut self, run: &str, baseline: &BTreeMap<String, f64>) -> Value {
        let Some(t) = &self.q.thermal else {
            return Value::Null;
        };
        let start = Instant::now();
        let hot = |now: &BTreeMap<String, f64>| -> Vec<String> {
            let over = now
                .iter()
                .filter(|(k, c)| baseline.get(*k).is_some_and(|b| **c > b + t.band_c));
            over.map(|(k, _)| k.clone()).collect()
        };
        let mut now = temps(&self.o.sysfs);
        while !hot(&now).is_empty() && start.elapsed() < t.timeout && !stopped() {
            pause(POLL.min(t.timeout.saturating_sub(start.elapsed())));
            now = temps(&self.o.sysfs);
        }
        let (hot, waited) = (hot(&now), start.elapsed().as_secs_f64());
        if !hot.is_empty() && !stopped() {
            let why = format!(
                "{} above start + {} °C after {waited:.0} s",
                hot.join(", "),
                t.band_c
            );
            self.send("thermal_timeout", run, "", &why);
        }
        json!({"baseline": baseline, "now": now, "waited_s": waited, "hot": hot})
    }

    /// Restores through serve, if the queue has one, and sends restore_ok (for
    /// the leftover journal only if one was open) or restore_failed.
    fn restore(&mut self, what: &str) -> bool {
        let Some(root) = &mut self.root else {
            return true;
        };
        match root.ask("restore") {
            Ok(s) if what == "leftover journal" && !s.starts_with("restored") => {}
            Ok(s) => self.send("restore_ok", "", "ok", &format!("{what}: {s}")),
            Err(e) => {
                self.send("restore_failed", "", "failed", &format!("{what}; {e}"));
                return false;
            }
        }
        true
    }

    /// Appends the event to events.jsonl, logs it and runs the notify command
    /// with it. Called only between runs. A failing notify is only logged.
    fn send(&mut self, event: &str, run: &str, status: &str, detail: &str) {
        let now = utc::now_s();
        let line = json!({
            "event": event, "time": now, "time_utc": utc::iso(now), "queue": self.id,
            "run": run, "status": status, "detail": detail,
        });
        if let Err(e) = writeln!(self.events, "{line}") {
            log(format!("write events.jsonl: {e}"));
        }
        log(&line);
        let Some((prog, args)) = self.q.notify.split_first() else {
            return;
        };
        let mut cmd = workload(prog, args, &lock::mark(&self.o.lock, &self.id));
        cmd.envs([
            ("MINION_EVENT", event),
            ("MINION_QUEUE", self.id.as_str()),
            ("MINION_RUN", run),
            ("MINION_STATUS", status),
            ("MINION_DETAIL", detail),
        ]);
        match run_with_timeout(cmd, NOTIFY_TIMEOUT) {
            Ok(Some(o)) if o.status.success() => {}
            Ok(Some(o)) => log(format!("notify {event}: {}", o.status)),
            Ok(None) => log(format!("notify {event}: killed after {NOTIFY_TIMEOUT:?}")),
            Err(e) => log(format!("notify {event}: {prog}: {e}")),
        }
    }
}

impl Run {
    fn json(&self) -> Value {
        json!({"run": self.id, "round": self.round, "position": self.position,
               "workload": self.workload, "profile": self.profile})
    }
}

/// Runs cmd, then kills its process group when cmd exits or, if it still runs,
/// after timeout. Returns its exit status and piped output, or None if it was killed.
pub fn run_with_timeout(mut cmd: Command, timeout: Duration) -> std::io::Result<Option<Output>> {
    let child = cmd.spawn()?;
    let pid = child.id() as i32;
    let (exited, wait) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let out = child.wait_with_output();
        let _ = exited.send(());
        out
    });
    let killed = wait.recv_timeout(timeout).is_err();
    kill(-pid, SIGKILL);
    let out = waiter.join().unwrap()?;
    Ok((!killed).then_some(out))
}

/// A workload or notify: stdin from /dev/null, in its own process group, with
/// MARK set, and killed if the runner dies. Its group is killed when it exits;
/// if the runner dies first, its children are left to reap.
pub fn workload(prog: &str, args: &[String], mark: &str) -> Command {
    let mut c = Command::new(prog);
    c.args(args)
        .env(lock::MARK, mark)
        .stdin(Stdio::null())
        .process_group(0);
    let runner = std::process::id() as i32;
    // SAFETY: prctl and getppid are async-signal-safe.
    unsafe {
        c.pre_exec(move || {
            if prctl(PR_SET_PDEATHSIG, SIGKILL as u64) != 0 || getppid() != runner {
                return Err(io::Error::other("the runner is gone"));
            }
            Ok(())
        });
    }
    c
}

/// Creates <out>/<name>-<UTC time>, with -2, -3, ... if a queue of that name
/// started in the same second. Returns the queue id and the dir.
fn new_dir(out: &Path, name: &str) -> Result<(String, PathBuf), String> {
    fs::create_dir_all(out).map_err(|e| format!("create {}: {e}", out.display()))?;
    let base = format!("{name}-{}", utc::stamp(now_ns(), false));
    for id in iter::once(base.clone()).chain((2..=100).map(|n| format!("{base}-{n}"))) {
        let dir = out.join(&id);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((id, dir)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("create {}: {e}", dir.display())),
        }
    }
    Err(format!("{base}: 100 queues of that name in one second"))
}

/// Checks a queue file. Unknown keys, bad values and names that are not plain
/// file names are refused; the profiles are checked against the machine later.
pub fn parse(v: &Value) -> Result<Queue, String> {
    let m = object(v, "queue", &KEYS)?;
    let get = |k: &str| m.get(k).unwrap_or(&Value::Null);
    let profiles: BTreeMap<String, State> =
        serde_json::from_value(get("profiles").clone()).map_err(|e| format!("profiles: {e}"))?;
    let workloads = get("workloads")
        .as_object()
        .ok_or("workloads: needs an object")?
        .iter()
        .map(|(n, w)| Ok((n.clone(), command(w, &format!("workload {n}"), &["cmd"])?)))
        .collect::<Result<_, String>>()?;
    let q = Queue {
        name: get("name").as_str().ok_or("name: needs a string")?.into(),
        reps: get("reps")
            .as_u64()
            .filter(|&r| r > 0)
            .ok_or("reps: needs a positive integer")?,
        seed: match get("seed") {
            Value::Null => now_ns() as u64,
            s => s.as_u64().ok_or("seed: needs an unsigned integer")?,
        },
        settle: seconds(get("settle_s"), SETTLE, "settle_s")?,
        meters: match get("meters") {
            Value::Null => vec!["time".into(), "rapl".into()],
            v => serde_json::from_value(v.clone()).map_err(|e| format!("meters: {e}"))?,
        },
        out: get("out").as_str().ok_or("out: needs a string")?.into(),
        notify: match get("notify") {
            Value::Null => vec![],
            n => command(n, "notify", &["cmd"])?,
        },
        thermal: match get("thermal") {
            Value::Null => None,
            t => Some(Thermal {
                band_c: match object(t, "thermal", &["band_c", "timeout_s"])
                    .map(|_| &t["band_c"])?
                {
                    Value::Null => 2.0,
                    b => b
                        .as_f64()
                        .filter(|b| *b >= 0.0)
                        .ok_or("thermal band_c: needs degrees >= 0")?,
                },
                timeout: seconds(&t["timeout_s"], THERMAL_TIMEOUT, "thermal timeout_s")?,
            }),
        },
        profiles,
        workloads,
    };
    if q.profiles.is_empty() || q.workloads.is_empty() {
        return Err("a queue needs a profile and a workload".into());
    }
    let names = q.profiles.keys().chain(q.workloads.keys());
    for n in names.chain([&q.name]) {
        let ok = n
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if n.is_empty() || n.len() > 64 || n.starts_with('.') || !ok {
            return Err(format!(
                "{n:?}: names take up to 64 letters, digits, '.', '_' and '-'"
            ));
        }
    }
    Ok(q)
}

/// v as an object that has only the given keys.
fn object<'a>(v: &'a Value, what: &str, keys: &[&str]) -> Result<&'a Map<String, Value>, String> {
    let m = v.as_object().ok_or(format!("{what}: needs an object"))?;
    match m.keys().find(|k| !keys.contains(&k.as_str())) {
        Some(k) => Err(format!("{what}: unknown key {k:?}")),
        None => Ok(m),
    }
}

/// The command of a {"cmd": [...]} object with only the given keys.
pub fn command(v: &Value, what: &str, keys: &[&str]) -> Result<Vec<String>, String> {
    let cmd = object(v, what, keys)?.get("cmd").cloned();
    let cmd: Vec<String> =
        serde_json::from_value(cmd.unwrap_or_default()).map_err(|e| format!("{what} cmd: {e}"))?;
    if cmd.is_empty() {
        return Err(format!("{what} cmd: needs a command"));
    }
    Ok(cmd)
}

pub fn seconds(v: &Value, default: Duration, what: &str) -> Result<Duration, String> {
    match v {
        Value::Null => Ok(default),
        s => s
            .as_f64()
            .and_then(|s| Duration::try_from_secs_f64(s).ok())
            .ok_or(format!("{what}: needs seconds >= 0")),
    }
}

pub fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let z = *state;
    let z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// reps rounds, each running every (profile, workload) once, in an order
/// shuffled by Fisher-Yates with the seeded generator.
pub fn plan(q: &Queue) -> Vec<Run> {
    let pairs: Vec<_> = q
        .profiles
        .keys()
        .flat_map(|p| q.workloads.keys().map(move |w| (p, w)))
        .collect();
    let mut rng = q.seed;
    let mut runs = vec![];
    for round in 1..=q.reps {
        let mut order = pairs.clone();
        for i in (1..order.len()).rev() {
            order.swap(i, (splitmix64(&mut rng) % (i as u64 + 1)) as usize);
        }
        for (position, (p, w)) in order.into_iter().enumerate() {
            runs.push(Run {
                id: format!("{:04}-{w}-{p}-r{round:02}", runs.len() + 1),
                round,
                position: position + 1,
                workload: w.clone(),
                profile: p.clone(),
            });
        }
    }
    runs
}

/// Each profile over the start state: every object any profile sets, at this
/// profile's value, or else at its start value unless the kernel forces another
/// one then. So a run's state never depends on the run before it.
fn resolve(
    sys: &Path,
    profiles: &BTreeMap<String, State>,
    start: &State,
) -> BTreeMap<String, State> {
    let profiles: BTreeMap<_, _> = profiles
        .iter()
        .map(|(n, p)| (n.clone(), settings::expand(sys, p)))
        .collect();
    let mut base = State::new();
    for (id, values) in profiles.values().flatten() {
        for obj in values.keys() {
            if let Some(v) = start.get(id).and_then(|s| s.get(obj)) {
                base.entry(id.clone())
                    .or_default()
                    .insert(obj.clone(), v.clone());
            }
        }
    }
    let target = |p: &State| {
        let mut t = base.clone();
        for (id, values) in p {
            t.entry(id.clone()).or_default().extend(values.clone());
        }
        let mut state = start.clone();
        for (id, values) in &t {
            state.entry(id.clone()).or_default().extend(values.clone());
        }
        for s in settings::SETTINGS {
            for (obj, f) in s.forced(sys, &state).unwrap_or_default() {
                if let Some(v) = t.get_mut(s.id()).and_then(|v| v.get_mut(&obj)) {
                    *v = f;
                }
            }
        }
        t
    };
    profiles
        .iter()
        .map(|(n, p)| (n.clone(), target(p)))
        .collect()
}

/// Whether state has target's values, where they can be read back.
fn matches(state: &Value, target: &State) -> bool {
    target.iter().all(|(id, values)| {
        let ok =
            |(obj, v): (&String, &String)| state[id][obj] == *v || !settings::readable(id, obj);
        values.iter().all(ok)
    })
}

extern "C" fn on_signal(sig: i32) {
    STOP.store(sig, SeqCst);
    let pid = WORKLOAD.load(SeqCst);
    if pid > 0 {
        kill(-pid, SIGTERM);
    }
}

/// From now on SIGHUP, SIGINT and SIGTERM stop the queue and the running workload.
fn stop_on_signals() {
    STOP.store(0, SeqCst);
    for sig in [SIGHUP, SIGINT, SIGTERM] {
        // SAFETY: on_signal only uses atomics and kill, which are async-signal-safe.
        unsafe { signal(sig, on_signal as *const () as usize) };
    }
}

/// Every hwmon temperature in °C, by "hwmon0/temp1".
fn temps(sys: &Path) -> BTreeMap<String, f64> {
    let mut temps = BTreeMap::new();
    for hw in fs::read_dir(sys.join("class/hwmon"))
        .into_iter()
        .flatten()
        .flatten()
    {
        for f in fs::read_dir(hw.path()).into_iter().flatten().flatten() {
            let name = f.file_name().into_string().unwrap_or_default();
            let Some(sensor) = name
                .strip_suffix("_input")
                .filter(|s| s.starts_with("temp"))
            else {
                continue;
            };
            let mc = fs::read_to_string(f.path())
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok());
            if let Some(mc) = mc {
                let hw = hw.file_name().to_string_lossy().into_owned();
                temps.insert(format!("{hw}/{sensor}"), mc / 1000.0);
            }
        }
    }
    temps
}

fn stopped() -> bool {
    STOP.load(SeqCst) != 0
}

/// Sleeps for d, or until a stop signal, which ends nanosleep early.
fn pause(d: Duration) {
    let mut left = Timespec {
        sec: d.as_secs() as i64,
        nsec: d.subsec_nanos().into(),
    };
    while !stopped() {
        let req = left;
        // SAFETY: both point to valid timespecs.
        if unsafe { nanosleep(&req, &mut left) } == 0 {
            break;
        }
    }
}

fn exit_text(s: ExitStatus) -> String {
    match s.code() {
        Some(c) => format!("exit {c}"),
        None => format!("signal {}", s.signal().unwrap_or(0)),
    }
}
