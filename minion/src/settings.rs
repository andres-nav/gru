use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::ffi::{EBUSY, geteuid};

/// Object ("policy0", "cpu3/state2") -> value as the kernel shows it.
pub type Values = BTreeMap<String, String>;
pub type State = BTreeMap<String, Values>;
/// Object -> the sysfs file that holds its value.
pub type Files = BTreeMap<String, PathBuf>;

/// A group of sysfs files, one per object. Objects are found under the sysfs
/// root, so a caller's object name is only a key and never becomes a path.
pub trait Setting {
    fn id(&self) -> &'static str;
    fn files(&self, sys: &Path) -> Files;
    /// Whether file may take value; a switch by default.
    fn allows(&self, _file: &Path, value: &str) -> bool {
        value == "0" || value == "1"
    }

    fn read(&self, sys: &Path) -> Result<Values, String> {
        let mut values = Values::new();
        for (obj, f) in self.files(sys) {
            match fs::read_to_string(&f) {
                Ok(s) => {
                    values.insert(obj, s.trim().to_string());
                }
                Err(e) if e.raw_os_error() == Some(EBUSY) => {} // offline CPU
                Err(e) => return Err(format!("read {}: {e}", f.display())),
            }
        }
        Ok(values)
    }

    fn validate(&self, sys: &Path, want: &Values) -> Result<(), String> {
        let files = self.files(sys);
        for (obj, value) in want {
            match files.get(obj) {
                Some(f) if self.allows(f, value) => {}
                Some(_) => return Err(format!("{} {obj}: {value:?} is not allowed", self.id())),
                None => return Err(format!("{} {obj}: no such object", self.id())),
            }
        }
        Ok(())
    }

    fn apply(&self, sys: &Path, want: &Values) -> Result<(), String> {
        write(self.id(), &self.files(sys), want.iter())
    }

    /// The values the kernel forces on this setting once state (every
    /// setting's values) is in place, or why it refuses state.
    fn forced(&self, _sys: &Path, _state: &State) -> Result<Values, String> {
        Ok(Values::new())
    }

    /// What writing want also sets, by the kernel's own rule.
    fn implied(&self, _sys: &Path, _want: &Values) -> Values {
        Values::new()
    }

    /// Whether a write to one object can change others: then a restore that
    /// changes any of them writes every value again, in order.
    fn coupled(&self) -> bool {
        false
    }

    /// Whether obj can be read back; if not, minion takes it as it last set it.
    fn readable(&self, _obj: &str) -> bool {
        true
    }
}

/// Writes each value to its object's file, in the order given.
fn write<'a>(
    id: &str,
    files: &Files,
    values: impl Iterator<Item = (&'a String, &'a String)>,
) -> Result<(), String> {
    for (obj, value) in values {
        let f = files
            .get(obj)
            .ok_or(format!("{id} {obj}: no such object"))?;
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(f)
            .and_then(|mut file| file.write_all(value.as_bytes()))
            .map_err(|e| format!("write {value:?} to {}: {e}", f.display()))?;
    }
    Ok(())
}

/// In write order: a setting comes before the ones whose valid range it defines.
#[rustfmt::skip]
pub const SETTINGS: [&dyn Setting; 8] = [&Governor, &Epp, &Turbo, &Freq, &IdleDisable, &Uncore, &RaplLimit, &Gpu];

struct Governor;
struct Epp;
struct Turbo;
struct Freq;
struct IdleDisable;
struct Uncore;
struct RaplLimit;
struct Gpu;

impl Setting for Governor {
    fn id(&self) -> &'static str {
        "cpu.governor"
    }
    fn files(&self, sys: &Path) -> Files {
        policy_files(sys, &[("", "scaling_governor")])
    }
    fn allows(&self, file: &Path, value: &str) -> bool {
        fs::read_to_string(file.with_file_name("scaling_available_governors"))
            .is_ok_and(|s| s.split_whitespace().any(|g| g == value))
    }
}

impl Setting for Epp {
    fn id(&self) -> &'static str {
        "cpu.epp"
    }
    fn files(&self, sys: &Path) -> Files {
        policy_files(sys, &[("", "energy_performance_preference")])
    }
    /// "default" is taken, but never read back.
    fn allows(&self, file: &Path, value: &str) -> bool {
        let all =
            fs::read_to_string(file.with_file_name("energy_performance_available_preferences"));
        value != "default" && all.is_ok_and(|s| s.split_whitespace().any(|p| p == value))
    }
    /// In active mode the performance governor holds EPP at performance and
    /// refuses other values (EBUSY).
    fn forced(&self, sys: &Path, state: &State) -> Result<Values, String> {
        let driver =
            |p: &str| read(&sys.join(format!("devices/system/cpu/cpufreq/{p}/scaling_driver")));
        let forced = state.get(self.id()).into_iter().flatten().filter(|(p, _)| {
            let gov = state.get("cpu.governor").and_then(|g| g.get(*p));
            gov.is_some_and(|g| g == "performance")
                && driver(p).is_some_and(|d| d == "intel_pstate" || d == "amd-pstate-epp")
        });
        Ok(forced
            .map(|(p, _)| (p.clone(), "performance".into()))
            .collect())
    }
}

impl Setting for Freq {
    fn id(&self) -> &'static str {
        "cpu.freq"
    }
    /// "policy0/min" and "policy0/max", in kHz.
    fn files(&self, sys: &Path) -> Files {
        policy_files(
            sys,
            &[("/min", "scaling_min_freq"), ("/max", "scaling_max_freq")],
        )
    }
    fn allows(&self, file: &Path, value: &str) -> bool {
        within(file, value, "cpuinfo_min_freq", "cpuinfo_max_freq", 1)
    }
    fn forced(&self, _: &Path, state: &State) -> Result<Values, String> {
        min_above_max(self.id(), state)
    }
    /// So that min <= max at every step, also on restore.
    fn apply(&self, sys: &Path, want: &Values) -> Result<(), String> {
        write(
            self.id(),
            &self.files(sys),
            freq_order(want, &self.read(sys)?).into_iter(),
        )
    }
}

/// Per policy, min first unless the new min is above the current max.
pub fn freq_order<'a>(want: &'a Values, now: &Values) -> Vec<(&'a String, &'a String)> {
    let min_first =
        |p: &str| khz(want.get(&format!("{p}/min"))) <= khz(now.get(&format!("{p}/max")));
    let mut order: Vec<_> = want.iter().collect();
    order.sort_by_key(|(obj, _)| {
        let (p, end) = obj.split_once('/').unwrap_or_default();
        (p.to_string(), (end == "min") != min_first(p))
    });
    order
}

fn khz(v: Option<&String>) -> Option<u64> {
    v?.parse().ok()
}

/// Refuses a state where an object's min is above its max.
fn min_above_max(id: &str, state: &State) -> Result<Values, String> {
    let f = state.get(id).cloned().unwrap_or_default();
    let over = f.iter().find_map(|(obj, min)| {
        let max = f.get(&format!("{}/max", obj.strip_suffix("/min")?))?;
        let why = format!("{id} {obj} {min} is above max {max}");
        (khz(Some(min)) > khz(Some(max))).then_some(why)
    });
    over.map_or(Ok(Values::new()), Err)
}

/// Whether value is a plain number, a multiple of step, between the numbers
/// in the files lo and hi beside file.
fn within(file: &Path, value: &str, lo: &str, hi: &str, step: u64) -> bool {
    let limit = |name| read(&file.with_file_name(name))?.parse::<u64>().ok();
    let v = value.parse::<u64>().ok().filter(|v| v.to_string() == value);
    v.is_some_and(|v| v % step == 0) && limit(lo) <= v && v <= limit(hi)
}

impl Setting for Turbo {
    fn id(&self) -> &'static str {
        "cpu.turbo"
    }
    fn files(&self, sys: &Path) -> Files {
        let f = sys.join("devices/system/cpu/intel_pstate/no_turbo");
        Files::from_iter(f.exists().then(|| ("no_turbo".into(), f)))
    }
}

impl Setting for IdleDisable {
    fn id(&self) -> &'static str {
        "cpu.idle.disable"
    }
    fn files(&self, sys: &Path) -> Files {
        numbered(&sys.join("devices/system/cpu"), "cpu")
            .into_iter()
            .flat_map(|(cpu, dir)| {
                numbered(&dir.join("cpuidle"), "state")
                    .into_iter()
                    .map(move |(state, d)| (format!("{cpu}/{state}"), d.join("disable")))
            })
            .collect()
    }
}

impl Setting for Uncore {
    fn id(&self) -> &'static str {
        "cpu.uncore"
    }
    /// "package_00_die_00/min", "uncore03/max", in kHz. Package entries sort
    /// before the domains (uncoreNN, TPMI) and are written first.
    fn files(&self, sys: &Path) -> Files {
        let dir = sys.join("devices/system/cpu/intel_uncore_frequency");
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        let entries = entries.filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            uncore_entry(&name).then(|| (name, e.path()))
        });
        let all = entries.flat_map(|(name, dir)| {
            [("min", "min_freq_khz"), ("max", "max_freq_khz")]
                .map(|(end, f)| (format!("{name}/{end}"), dir.join(f)))
        });
        all.filter(|(_, f)| f.exists()).collect()
    }
    /// The drivers keep a ratio of 100 MHz.
    fn allows(&self, file: &Path, value: &str) -> bool {
        within(
            file,
            value,
            "initial_min_freq_khz",
            "initial_max_freq_khz",
            100_000,
        )
    }
    fn forced(&self, _: &Path, state: &State) -> Result<Values, String> {
        min_above_max(self.id(), state)
    }
    /// With TPMI, a package entry sets the domains of its package.
    fn implied(&self, sys: &Path, want: &Values) -> Values {
        let files = self.files(sys);
        let package = |f: &Path| read(&f.with_file_name("package_id"))?.parse::<u64>().ok();
        let mut implied = Values::new();
        for (obj, v) in want {
            let Some((entry, end)) = obj.split_once('/') else {
                continue;
            };
            let pkg = entry
                .strip_prefix("package_")
                .and_then(|r| r.split('_').next());
            let Some(pkg) = pkg.and_then(|p| p.parse::<u64>().ok()) else {
                continue;
            };
            for (d, f) in &files {
                let domain = d.starts_with("uncore") && d.ends_with(&format!("/{end}"));
                if domain && package(f) == Some(pkg) && !want.contains_key(d) {
                    implied.insert(d.clone(), v.clone());
                }
            }
        }
        implied
    }
    /// An entry at a time, packages first, so min <= max at every step.
    fn apply(&self, sys: &Path, want: &Values) -> Result<(), String> {
        let files = self.files(sys);
        let mut entries: BTreeMap<&str, Values> = BTreeMap::new();
        for (obj, v) in want {
            let entry = obj.split_once('/').map_or(obj.as_str(), |(e, _)| e);
            entries
                .entry(entry)
                .or_default()
                .insert(obj.clone(), v.clone());
        }
        for part in entries.values() {
            write(
                self.id(),
                &files,
                freq_order(part, &self.read(sys)?).into_iter(),
            )?;
        }
        Ok(())
    }
    fn coupled(&self) -> bool {
        true
    }
}

/// package_NN_die_NN or uncoreNN.
fn uncore_entry(name: &str) -> bool {
    match name
        .strip_prefix("package_")
        .and_then(|r| r.split_once("_die_"))
    {
        Some((p, d)) => digits(p) && digits(d),
        None => name.strip_prefix("uncore").is_some_and(digits),
    }
}

impl Setting for RaplLimit {
    fn id(&self) -> &'static str {
        "rapl.limit"
    }
    /// "package-0/power" (µW) and "package-0/window" (µs): the long-term limit
    /// of each package zone. Never psys, whose limit covers the whole platform.
    fn files(&self, sys: &Path) -> Files {
        let zones = numbered(&sys.join("class/powercap"), "intel-rapl:").into_iter();
        let all = zones.filter_map(|(_, dir)| {
            let name = read(&dir.join("name"))?;
            let n = name.strip_prefix("package-")?;
            let long = read(&dir.join("constraint_0_name")).is_some_and(|c| c == "long_term");
            (long && digits(n)).then(|| {
                [("power", "power_limit_uw"), ("window", "time_window_us")].map(|(end, f)| {
                    (
                        format!("{name}/{end}"),
                        dir.join(format!("constraint_0_{f}")),
                    )
                })
            })
        });
        all.flatten().filter(|(_, f)| f.exists()).collect()
    }
    /// A power limit up to the zone's maximum power (its TDP); any window.
    fn allows(&self, file: &Path, value: &str) -> bool {
        let max = file
            .ends_with("constraint_0_power_limit_uw")
            .then_some("constraint_0_max_power_uw");
        let v = value
            .parse::<u64>()
            .ok()
            .filter(|v| *v > 0 && v.to_string() == value);
        let limit = |name| {
            read(&file.with_file_name(name))?
                .parse::<u64>()
                .ok()
                .filter(|m| *m > 0)
        };
        v.is_some() && max.is_none_or(|m| v <= limit(m))
    }
}

/// The GPUs, through the system's nvidia-smi (why: docs/MINION.md):
/// "gpu0/power" in W as it shows it ("72.00") and "gpu0/clocks", the locked
/// graphics clock in MHz or "default". No query shows locked clocks, so they
/// read as "default" and minion takes them as it last set them.
impl Setting for Gpu {
    fn id(&self) -> &'static str {
        "gpu"
    }
    fn files(&self, _: &Path) -> Files {
        Files::new()
    }
    fn read(&self, sys: &Path) -> Result<Values, String> {
        let gpus = gpus(sys).unwrap_or_default().into_iter();
        let all = gpus.flat_map(|g| {
            let power = g.power.map(|p| (format!("gpu{}/power", g.index), p));
            power
                .into_iter()
                .chain([(format!("gpu{}/clocks", g.index), "default".into())])
        });
        Ok(all.collect())
    }
    fn validate(&self, sys: &Path, want: &Values) -> Result<(), String> {
        if want.is_empty() {
            return Ok(());
        }
        let gpus = gpus(sys)?;
        for (obj, value) in want {
            let no = || format!("gpu {obj}: no such object");
            let (gpu, what) = obj.split_once('/').ok_or_else(no)?;
            let g = gpus
                .iter()
                .find(|g| format!("gpu{}", g.index) == gpu)
                .ok_or_else(no)?;
            if g.persistence != "Enabled" {
                return Err(format!(
                    "gpu {gpu}: persistence mode is off, so the driver would drop the setting when its last client exits: turn it on first (nvidia-persistenced)"
                ));
            }
            let ok = match what {
                "power" if g.power.is_some() => value
                    .parse::<f64>()
                    .is_ok_and(|w| format!("{w:.2}") == *value && g.min <= w && w <= g.max),
                "clocks" if value == "default" => true,
                "clocks" => {
                    let out = nvidia_smi(
                        sys,
                        &["-i", &g.index, "--query-supported-clocks=graphics", CSV],
                    )?;
                    let mhz: Vec<u64> = out.lines().filter_map(|l| l.trim().parse().ok()).collect();
                    let v = value
                        .parse::<u64>()
                        .ok()
                        .filter(|v| v.to_string() == *value);
                    v.is_some_and(|v| mhz.iter().min() <= Some(&v) && Some(&v) <= mhz.iter().max())
                }
                _ => return Err(no()),
            };
            if !ok {
                return Err(format!("gpu {obj}: {value:?} is not allowed"));
            }
        }
        Ok(())
    }
    fn apply(&self, sys: &Path, want: &Values) -> Result<(), String> {
        for (obj, value) in want {
            let bad = || format!("gpu {obj}: {value:?} is not allowed");
            let (gpu, what) = obj.split_once('/').ok_or_else(bad)?;
            let i = gpu
                .strip_prefix("gpu")
                .filter(|i| digits(i))
                .ok_or_else(bad)?;
            let lock = format!("{value},{value}");
            let args = match (what, value.as_str()) {
                ("clocks", "default") => vec!["-i", i, "-rgc"],
                ("clocks", v) if digits(v) => vec!["-i", i, "-lgc", &lock],
                ("power", v) if v.parse::<f64>().is_ok() && digits(&v.replace('.', "")) => {
                    vec!["-i", i, "-pl", v]
                }
                _ => return Err(bad()),
            };
            nvidia_smi(sys, &args)?;
        }
        Ok(())
    }
    fn readable(&self, obj: &str) -> bool {
        !obj.ends_with("/clocks")
    }
}

const CSV: &str = "--format=csv,noheader,nounits";
const NVIDIA_SMI_TIMEOUT: Duration = Duration::from_secs(30);

struct GpuInfo {
    index: String,
    persistence: String,
    power: Option<String>,
    min: f64,
    max: f64,
}

/// The GPUs nvidia-smi lists; none if it is not installed.
fn gpus(sys: &Path) -> Result<Vec<GpuInfo>, String> {
    if !nvidia_smi_path(sys).exists() {
        return Ok(vec![]);
    }
    let q = "--query-gpu=index,persistence_mode,power.limit,power.min_limit,power.max_limit";
    let out = nvidia_smi(sys, &[q, CSV])?;
    out.lines()
        .map(|l| match l.split(", ").collect::<Vec<_>>()[..] {
            [index, persistence, power, min, max] if digits(index) => {
                let limits = (power.parse::<f64>(), min.parse::<f64>(), max.parse::<f64>());
                let (power, min, max) = match limits {
                    (Ok(_), Ok(min), Ok(max)) => (Some(power.to_string()), min, max),
                    _ => (None, 0.0, 0.0), // [N/A]: no power limit
                };
                Ok(GpuInfo {
                    index: index.into(),
                    persistence: persistence.into(),
                    power,
                    min,
                    max,
                })
            }
            _ => Err(format!("nvidia-smi: unexpected line {l:?}")),
        })
        .collect()
}

/// /usr/bin/nvidia-smi, or the one beside a test's sysfs tree.
fn nvidia_smi_path(sys: &Path) -> PathBuf {
    sys.parent()
        .unwrap_or(Path::new("/"))
        .join("usr/bin/nvidia-smi")
}

/// Runs nvidia-smi in / with an empty environment, if root (or the caller, in
/// tests) owns it and nobody else can write it. Kills it, and only it, after 30 s.
fn nvidia_smi(sys: &Path, args: &[&str]) -> Result<String, String> {
    let bin = nvidia_smi_path(sys);
    let m = fs::metadata(&bin).map_err(|e| format!("{}: {e}", bin.display()))?;
    if ![0, geteuid()].contains(&m.uid()) || m.mode() & 0o022 != 0 || !m.is_file() {
        return Err(format!(
            "{} is not root's file, or others can write it",
            bin.display()
        ));
    }
    let mut child = Command::new(&bin)
        .args(args)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    let start = Instant::now();
    while child
        .try_wait()
        .map_err(|e| format!("nvidia-smi: {e}"))?
        .is_none()
    {
        if start.elapsed() > NVIDIA_SMI_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("nvidia-smi {}: no answer in 30 s", args.join(" ")));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("nvidia-smi: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "nvidia-smi {}: {} {}",
            args.join(" "),
            text.trim(),
            why.trim()
        ));
    }
    Ok(text)
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Each cpufreq policy's files that exist, as (object suffix, file name) say.
fn policy_files(sys: &Path, files: &[(&str, &str)]) -> Files {
    let policies = numbered(&sys.join("devices/system/cpu/cpufreq"), "policy");
    let all = policies.iter().flat_map(|(p, dir)| {
        files
            .iter()
            .map(move |(end, f)| (format!("{p}{end}"), dir.join(f)))
    });
    all.filter(|(_, f)| f.exists()).collect()
}

fn read(f: &Path) -> Option<String> {
    Some(fs::read_to_string(f).ok()?.trim().to_string())
}

/// Entries of dir named prefix followed by digits ("cpu12", "policy0").
fn numbered(dir: &Path, prefix: &str) -> Vec<(String, PathBuf)> {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let ok = name.strip_prefix(prefix).is_some_and(digits);
            ok.then(|| (name, e.path()))
        })
        .collect()
}

pub fn snapshot(sys: &Path) -> Result<State, String> {
    SETTINGS
        .iter()
        .map(|s| Ok((s.id().to_string(), s.read(sys)?)))
        .collect()
}

/// Refuses unknown settings, unknown objects, values outside the allowlist, and
/// what the kernel would refuse or override once the profile is in place.
pub fn validate(sys: &Path, profile: &State) -> Result<(), String> {
    let mut state = snapshot(sys)?;
    for (id, want) in profile {
        find(id)
            .ok_or(format!("unknown setting {id:?}"))?
            .validate(sys, want)?;
    }
    for (id, values) in expand(sys, profile) {
        state.entry(id).or_default().extend(values);
    }
    for s in SETTINGS {
        for (obj, f) in s.forced(sys, &state)? {
            if profile
                .get(s.id())
                .and_then(|p| p.get(&obj))
                .is_some_and(|v| *v != f)
            {
                return Err(format!("{} {obj}: the kernel forces {f:?} here", s.id()));
            }
        }
    }
    Ok(())
}

/// The profile with what its values imply (the domains a package's uncore
/// limit sets), so a queue holds those too.
pub fn expand(sys: &Path, profile: &State) -> State {
    let all = profile.iter().map(|(id, want)| {
        let mut values = find(id).map(|s| s.implied(sys, want)).unwrap_or_default();
        values.extend(want.clone());
        (id.clone(), values)
    });
    all.collect()
}

/// Whether setting id's object obj can be read back.
pub fn readable(id: &str, obj: &str) -> bool {
    find(id).is_none_or(|s| s.readable(obj))
}

fn find(id: &str) -> Option<&'static dyn Setting> {
    SETTINGS.into_iter().find(|s| s.id() == id)
}
