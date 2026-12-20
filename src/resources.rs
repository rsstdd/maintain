//! Resource checks: memory and swap pressure, sustained CPU load, runaway or
//! memory-hungry processes, zombies, busy or piling-up Docker containers,
//! Ollama models pinned in memory, running VMs and other WSL distros, and
//! Windows memory as seen from WSL.
//!
//! Everything here only reports. Running VMs, containers and models are listed
//! as information, since they're usually deliberate; only real pressure, a
//! process stuck at high CPU, or things that keep accumulating are warnings.

use std::process::{Command, Stdio};

use crate::health::Finding;
use crate::platform::{Os, Platform};
use crate::sys;

/// A process using this much CPU on average ...
const RUNAWAY_CPU_PERCENT: f64 = 80.0;
/// ... for at least this long is reported as runaway.
const RUNAWAY_MIN_SECS: u64 = 3600;
/// A single process holding more than this share of RAM is reported.
const HOG_MEM_FRACTION: f64 = 0.25;
const ZOMBIE_WARN: usize = 5;
const STOPPED_CONTAINER_WARN: usize = 10;
const DANGLING_IMAGE_WARN: usize = 10;
const HYPERV_UPTIME_WARN_HOURS: u64 = 7 * 24;

pub fn run(p: &Platform) -> Vec<Finding> {
    let mut out = Vec::new();
    let total_kb = match p.os {
        Os::Linux => {
            let mem = std::fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|s| parse_meminfo(&s));
            if let Some(m) = &mem {
                out.push(linux_memory_finding(m));
            }
            mem.map(|m| m.total_kb)
        }
        Os::Mac => {
            out.extend(mac_memory());
            sys::output("sysctl", &["-n", "hw.memsize"])
                .and_then(|(_, s)| s.trim().parse::<u64>().ok())
                .map(|b| b / 1024)
        }
        Os::Other => None,
    };
    out.extend(load());
    if let Some((_, ps)) = sys::output("ps", &["-axo", "pid=,etime=,pcpu=,rss=,stat=,comm="]) {
        out.extend(process_findings(
            &parse_ps(&ps),
            total_kb.unwrap_or(0),
            std::process::id(),
        ));
    }
    out.extend(docker());
    out.extend(ollama());
    out.extend(vms(p));
    if p.wsl {
        out.extend(windows_side());
    }
    out
}

// ---------------------------------------------------------------- memory

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meminfo {
    pub total_kb: u64,
    pub avail_kb: u64,
    pub swap_total_kb: u64,
    pub swap_free_kb: u64,
}

pub fn parse_meminfo(s: &str) -> Option<Meminfo> {
    let get = |key: &str| {
        s.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
    };
    Some(Meminfo {
        total_kb: get("MemTotal")?,
        avail_kb: get("MemAvailable")?,
        swap_total_kb: get("SwapTotal").unwrap_or(0),
        swap_free_kb: get("SwapFree").unwrap_or(0),
    })
}

fn gib(kb: u64) -> String {
    format!("{:.1} GiB", kb as f64 / 1_048_576.0)
}

pub fn linux_memory_finding(m: &Meminfo) -> Finding {
    let swap_used = m.swap_total_kb.saturating_sub(m.swap_free_kb);
    let msg = format!(
        "{} of {} available, {} swap in use",
        gib(m.avail_kb),
        gib(m.total_kb),
        gib(swap_used)
    );
    let low_mem = (m.avail_kb as f64) < m.total_kb as f64 * 0.10;
    let heavy_swap = swap_used > 512 * 1024 && swap_used as f64 > m.swap_total_kb as f64 * 0.5;
    if low_mem || heavy_swap {
        Finding::warn("memory", format!("{msg}; the system is short on memory"))
    } else {
        Finding::ok("memory", msg)
    }
}

/// `memory_pressure -Q` prints "System-wide memory free percentage: 45%".
pub fn parse_mac_free_percent(s: &str) -> Option<u8> {
    s.lines()
        .find(|l| l.contains("free percentage"))?
        .rsplit(':')
        .next()?
        .trim()
        .trim_end_matches('%')
        .parse()
        .ok()
}

/// `sysctl -n vm.swapusage` prints "total = 2048.00M  used = 1024.00M  free = ...".
pub fn parse_mac_swap_used_mb(s: &str) -> Option<f64> {
    let rest = s.split("used =").nth(1)?.split_whitespace().next()?;
    let (num, unit) = rest.split_at(rest.len().checked_sub(1)?);
    let n: f64 = num.parse().ok()?;
    Some(match unit {
        "G" => n * 1024.0,
        "K" => n / 1024.0,
        _ => n,
    })
}

fn mac_memory() -> Option<Finding> {
    let free =
        sys::output("memory_pressure", &["-Q"]).and_then(|(_, s)| parse_mac_free_percent(&s))?;
    let swap = sys::output("sysctl", &["-n", "vm.swapusage"])
        .and_then(|(_, s)| parse_mac_swap_used_mb(&s))
        .unwrap_or(0.0);
    let msg = format!(
        "{free}% of memory free, {:.1} GiB swap in use",
        swap / 1024.0
    );
    Some(if free < 10 {
        Finding::warn("memory", format!("{msg}; the system is short on memory"))
    } else {
        Finding::ok("memory", msg)
    })
}

// ---------------------------------------------------------------- load

/// The 15-minute load average from `/proc/loadavg` ("0.62 0.27 0.12 1/234 5678")
/// or macOS `sysctl -n vm.loadavg` ("{ 1.23 1.10 1.00 }").
pub fn parse_load15(s: &str) -> Option<f64> {
    s.split_whitespace()
        .filter_map(|t| t.parse::<f64>().ok())
        .nth(2)
}

pub fn load_finding(load15: f64, cpus: usize) -> Finding {
    let msg = format!("15-minute load {load15:.2} on {cpus} CPUs");
    if load15 > cpus as f64 * 1.5 {
        Finding::warn(
            "cpu load",
            format!("{msg}; the machine has been overloaded for a while"),
        )
    } else {
        Finding::ok("cpu load", msg)
    }
}

fn load() -> Option<Finding> {
    let raw = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .or_else(|| sys::output("sysctl", &["-n", "vm.loadavg"]).map(|(_, s)| s))?;
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    Some(load_finding(parse_load15(&raw)?, cpus))
}

// ---------------------------------------------------------------- processes

#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub secs: u64,
    pub cpu: f64,
    pub rss_kb: u64,
    pub stat: String,
    pub comm: String,
}

/// `ps` elapsed time: `[[dd-]hh:]mm:ss`.
pub fn parse_etime(s: &str) -> Option<u64> {
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, s),
    };
    let parts: Vec<u64> = rest
        .split(':')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let (h, m, sec) = match parts[..] {
        [m, s] => (0, m, s),
        [h, m, s] => (h, m, s),
        _ => return None,
    };
    Some(days * 86_400 + h * 3600 + m * 60 + sec)
}

/// Rows of `ps -axo pid=,etime=,pcpu=,rss=,stat=,comm=`. The command is the
/// rest of the line, since macOS paths can contain spaces.
pub fn parse_ps(out: &str) -> Vec<Proc> {
    out.lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let secs = parse_etime(it.next()?)?;
            let cpu = it.next()?.parse().ok()?;
            let rss_kb = it.next()?.parse().ok()?;
            let stat = it.next()?.to_string();
            let comm = it.collect::<Vec<_>>().join(" ");
            let comm = comm.rsplit('/').next().unwrap_or(&comm).to_string();
            Some(Proc {
                pid,
                secs,
                cpu,
                rss_kb,
                stat,
                comm,
            })
        })
        .collect()
}

fn hours(secs: u64) -> String {
    if secs >= 86_400 {
        format!("{:.1} days", secs as f64 / 86_400.0)
    } else {
        format!("{:.1} h", secs as f64 / 3600.0)
    }
}

pub fn process_findings(procs: &[Proc], total_kb: u64, self_pid: u32) -> Vec<Finding> {
    let mut out = Vec::new();
    let live = || procs.iter().filter(|p| p.pid != self_pid && p.rss_kb > 0);

    let mut runaway: Vec<&Proc> = live()
        .filter(|p| p.cpu >= RUNAWAY_CPU_PERCENT && p.secs >= RUNAWAY_MIN_SECS)
        .collect();
    runaway.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
    if runaway.is_empty() {
        out.push(Finding::ok("processes", "no process stuck at high CPU"));
    } else {
        let list: Vec<String> = runaway
            .iter()
            .take(3)
            .map(|p| {
                format!(
                    "{} (pid {}, {:.0}% for {})",
                    p.comm,
                    p.pid,
                    p.cpu,
                    hours(p.secs)
                )
            })
            .collect();
        out.push(Finding::warn(
            "processes",
            format!(
                "high CPU for over an hour: {}; stuck dev servers, watchers or builds?",
                list.join(", ")
            ),
        ));
    }

    if total_kb > 0 {
        let mut hogs: Vec<&Proc> = live()
            .filter(|p| p.rss_kb as f64 > total_kb as f64 * HOG_MEM_FRACTION)
            .collect();
        hogs.sort_by_key(|p| std::cmp::Reverse(p.rss_kb));
        if !hogs.is_empty() {
            let list: Vec<String> = hogs
                .iter()
                .take(3)
                .map(|p| format!("{} (pid {}, {})", p.comm, p.pid, gib(p.rss_kb)))
                .collect();
            out.push(Finding::warn(
                "processes",
                format!("using over a quarter of RAM: {}", list.join(", ")),
            ));
        }
    }

    let zombies = procs.iter().filter(|p| p.stat.starts_with('Z')).count();
    if zombies >= ZOMBIE_WARN {
        out.push(Finding::warn(
            "processes",
            format!("{zombies} zombie processes; a parent isn't reaping its children"),
        ));
    }
    out
}

// ---------------------------------------------------------------- docker

#[derive(Debug, Clone, PartialEq)]
pub struct ContainerStat {
    pub name: String,
    pub cpu: f64,
    pub mem_percent: f64,
    pub mem: String,
}

/// `docker stats --no-stream --format '{{.Name}}\t{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}'`.
pub fn parse_docker_stats(out: &str) -> Vec<ContainerStat> {
    let pct = |s: &str| s.trim().trim_end_matches('%').parse::<f64>().ok();
    out.lines()
        .filter_map(|l| {
            let cols: Vec<&str> = l.split('\t').collect();
            let [name, cpu, mem, mem_pct] = cols[..] else {
                return None;
            };
            Some(ContainerStat {
                name: name.into(),
                cpu: pct(cpu)?,
                mem_percent: pct(mem_pct)?,
                mem: mem.split('/').next().unwrap_or(mem).trim().into(),
            })
        })
        .collect()
}

pub fn docker_findings(
    running: &[ContainerStat],
    stopped: usize,
    dangling_images: usize,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let busy: Vec<String> = running
        .iter()
        // `docker stats` is a snapshot, so CPU alone would flag a brief burst.
        // Sustained CPU is caught by the process check (on Linux, container
        // processes are ordinary host processes).
        .filter(|c| c.mem_percent >= HOG_MEM_FRACTION * 100.0)
        .map(|c| format!("{} ({:.0}% CPU, {})", c.name, c.cpu, c.mem))
        .collect();
    if !busy.is_empty() {
        out.push(Finding::warn(
            "containers",
            format!("using over a quarter of RAM: {}", busy.join(", ")),
        ));
    } else if running.is_empty() {
        out.push(Finding::ok("containers", "no containers running"));
    } else {
        let list: Vec<String> = running
            .iter()
            .map(|c| format!("{} ({:.0}% CPU, {})", c.name, c.cpu, c.mem))
            .collect();
        out.push(Finding::ok(
            "containers",
            format!("running: {}", list.join(", ")),
        ));
    }

    if stopped >= STOPPED_CONTAINER_WARN {
        out.push(Finding::warn(
            "containers",
            format!("{stopped} stopped containers kept around; review with `docker ps -a`, remove with `docker container prune`"),
        ));
    }
    if dangling_images >= DANGLING_IMAGE_WARN {
        out.push(Finding::warn(
            "containers",
            format!("{dangling_images} dangling images; `docker image prune` (the weekly cleanup does this)"),
        ));
    }
    out
}

fn count_lines(program: &str, args: &[&str]) -> Option<usize> {
    let (code, out) = sys::output(program, args)?;
    (code == 0).then(|| out.lines().filter(|l| !l.trim().is_empty()).count())
}

fn docker() -> Vec<Finding> {
    // Quick probes only; `docker system df` can take minutes on a full host.
    let Some(stopped) = count_lines(
        "docker",
        &[
            "ps",
            "-aq",
            "--filter",
            "status=exited",
            "--filter",
            "status=created",
        ],
    ) else {
        return Vec::new(); // not installed or daemon not running
    };
    let dangling = count_lines(
        "docker",
        &["image", "ls", "-q", "--filter", "dangling=true"],
    )
    .unwrap_or(0);
    let running = sys::output(
        "docker",
        &[
            "stats",
            "--no-stream",
            "--format",
            "{{.Name}}\t{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}",
        ],
    )
    .map(|(_, s)| parse_docker_stats(&s))
    .unwrap_or_default();
    docker_findings(&running, stopped, dangling)
}

// ---------------------------------------------------------------- ollama

/// `(name, size, until)` rows of `ollama ps`. Columns are separated by two or more spaces.
pub fn parse_ollama_ps(out: &str) -> Vec<(String, String, String)> {
    out.lines()
        .skip(1)
        .filter_map(|l| {
            let cols: Vec<&str> = l
                .split("  ")
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .collect();
            (cols.len() >= 3).then(|| {
                (
                    cols[0].to_string(),
                    cols.get(2).unwrap_or(&"").to_string(),
                    cols.last().unwrap_or(&"").to_string(),
                )
            })
        })
        .collect()
}

pub fn ollama_finding(models: &[(String, String, String)]) -> Finding {
    if models.is_empty() {
        return Finding::ok("ollama", "no models loaded");
    }
    let list: Vec<String> = models
        .iter()
        .map(|(n, s, _)| format!("{n} ({s})"))
        .collect();
    let pinned = models
        .iter()
        .any(|(_, _, until)| until.to_ascii_lowercase().contains("forever"));
    if pinned {
        Finding::warn(
            "ollama",
            format!(
                "kept in memory forever: {}; set a keep_alive or run `ollama stop <model>`",
                list.join(", ")
            ),
        )
    } else {
        Finding::ok("ollama", format!("loaded: {}", list.join(", ")))
    }
}

fn ollama() -> Option<Finding> {
    let (code, out) = sys::output("ollama", &["ps"])?;
    (code == 0).then(|| ollama_finding(&parse_ollama_ps(&out)))
}

// ---------------------------------------------------------------- VMs

fn names(program: &str, args: &[&str], pick: impl Fn(&str) -> Option<String>) -> Vec<String> {
    sys::output(program, args)
        .filter(|(code, _)| *code == 0)
        .map(|(_, out)| out.lines().filter_map(&pick).collect())
        .unwrap_or_default()
}

/// VirtualBox `list runningvms` rows look like `"name" {uuid}`.
pub fn parse_vbox(line: &str) -> Option<String> {
    Some(line.split('"').nth(1)?.to_string())
}

fn vms(p: &Platform) -> Option<Finding> {
    let nonempty = |l: &str| {
        let l = l.trim();
        (!l.is_empty()).then(|| l.to_string())
    };
    let mut running = Vec::new();
    running.extend(names("VBoxManage", &["list", "runningvms"], parse_vbox));
    if p.os == Os::Linux {
        running.extend(names(
            "virsh",
            &["list", "--name", "--state-running"],
            nonempty,
        ));
    }
    running.extend(names("multipass", &["list", "--format", "csv"], |l| {
        let mut cols = l.split(',');
        let name = cols.next()?;
        (cols.next()? == "Running").then(|| name.to_string())
    }));
    if p.os == Os::Mac {
        running.extend(names(
            "prlctl",
            &["list", "-o", "name", "--no-header"],
            nonempty,
        ));
        running.extend(names("utmctl", &["list"], |l| {
            l.contains("started")
                .then(|| l.split_whitespace().last().unwrap_or(l).to_string())
        }));
    }
    (!running.is_empty()).then(|| Finding::ok("vms", format!("running: {}", running.join(", "))))
}

// ---------------------------------------------------------------- Windows side (WSL)

/// `wsl.exe` prints UTF-16LE.
pub fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

pub fn other_distros(running: &str, current: &str) -> Vec<String> {
    running
        .lines()
        .map(|l| l.trim().trim_matches('\u{feff}'))
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case(current))
        .map(String::from)
        .collect()
}

/// `key=value` lines printed by the PowerShell probe.
pub fn parse_kv(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter_map(|l| {
            let (k, v) = l.trim().split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

pub fn windows_findings(kv: &[(String, String)]) -> Vec<Finding> {
    let get = |k: &str| kv.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str());
    let num = |k: &str| get(k).and_then(|v| v.trim().parse::<u64>().ok());
    let mut out = Vec::new();

    if let (Some(free), Some(total)) = (num("free_kb"), num("total_kb")) {
        let vmmem = num("vmmem_mb")
            .map(|mb| format!("; WSL is using {:.1} GiB", mb as f64 / 1024.0))
            .unwrap_or_default();
        let msg = format!("Windows has {} of {} free{vmmem}", gib(free), gib(total));
        out.push(if (free as f64) < total as f64 * 0.10 {
            Finding::warn(
                "windows memory",
                format!("{msg}; Windows is short on memory"),
            )
        } else {
            Finding::ok("windows memory", msg)
        });
    }

    let vms: Vec<(String, u64)> = kv
        .iter()
        .filter(|(k, _)| k == "vm")
        .filter_map(|(_, v)| {
            let (name, h) = v.rsplit_once('|')?;
            Some((name.to_string(), h.trim().parse().ok()?))
        })
        .collect();
    if !vms.is_empty() {
        let list: Vec<String> = vms
            .iter()
            .map(|(n, h)| format!("{n} (up {})", hours(h * 3600)))
            .collect();
        let long = vms.iter().any(|(_, h)| *h >= HYPERV_UPTIME_WARN_HOURS);
        out.push(if long {
            Finding::warn(
                "hyper-v",
                format!("running for over a week: {}", list.join(", ")),
            )
        } else {
            Finding::ok("hyper-v", format!("running: {}", list.join(", ")))
        });
    }
    out
}

const WINDOWS_PROBE: &str = "$os = Get-CimInstance Win32_OperatingSystem; \
    \"free_kb=$($os.FreePhysicalMemory)\"; \"total_kb=$($os.TotalVisibleMemorySize)\"; \
    $v = Get-Process vmmemWSL,vmmem -ErrorAction SilentlyContinue | Measure-Object WorkingSet64 -Sum; \
    if ($v.Count) { \"vmmem_mb=$([math]::Round($v.Sum / 1MB))\" }; \
    try { Get-VM -ErrorAction Stop | Where-Object State -eq 'Running' | \
      ForEach-Object { \"vm=$($_.Name)|$([math]::Floor($_.Uptime.TotalHours))\" } } catch {}";

fn windows_side() -> Vec<Finding> {
    let mut out = Vec::new();
    let probe = format!("{WINDOWS_PROBE}; \"probe_complete=resources\"");
    out.extend(windows_resource_findings(sys::probe(
        &sys::win(sys::POWERSHELL),
        &["-NoProfile", "-NonInteractive", "-Command", &probe],
        "probe_complete=resources",
    )));
    let current = std::env::var("WSL_DISTRO_NAME").unwrap_or_default();
    match Command::new(sys::win(sys::WSL))
        .args(["-l", "--running", "-q"])
        .stdin(Stdio::null())
        .output()
    {
        Ok(o) if o.status.success() => {
            let others = other_distros(&decode_utf16le(&o.stdout), &current);
            if !others.is_empty() {
                out.push(Finding::ok(
                    "wsl distros",
                    format!("also running: {}", others.join(", ")),
                ));
            }
        }
        Ok(o) => out.push(Finding::warn(
            "wsl distros",
            format!(
                "could not list running WSL distros: exited with {}",
                o.status
            ),
        )),
        Err(error) => out.push(Finding::warn(
            "wsl distros",
            format!("could not list running WSL distros: {error}"),
        )),
    }
    out
}

fn windows_resource_findings(result: Result<String, String>) -> Vec<Finding> {
    match result {
        Ok(s) => {
            let kv = parse_kv(&s);
            let has_memory = ["free_kb", "total_kb"].iter().all(|required| {
                kv.iter().any(|(key, value)| {
                    key == required && value.parse::<u64>().is_ok_and(|amount| amount > 0)
                })
            });
            if has_memory {
                windows_findings(&kv)
            } else {
                vec![Finding::warn(
                    "windows resources probe",
                    "could not check Windows memory and virtual machines: required system data is missing",
                )]
            }
        }
        Err(error) => vec![Finding::warn(
            "windows resources probe",
            format!("could not check Windows memory and virtual machines: {error}"),
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, secs: u64, cpu: f64, rss_kb: u64, stat: &str, comm: &str) -> Proc {
        Proc {
            pid,
            secs,
            cpu,
            rss_kb,
            stat: stat.into(),
            comm: comm.into(),
        }
    }

    #[test]
    fn meminfo() {
        let s = "MemTotal:       16384000 kB\nMemFree:  1 kB\nMemAvailable:    1000000 kB\nSwapTotal:       4194304 kB\nSwapFree:        1000000 kB\n";
        let m = parse_meminfo(s).unwrap();
        assert_eq!(m.total_kb, 16_384_000);
        assert!(linux_memory_finding(&m).is_warn()); // ~6% available
        let healthy = Meminfo {
            total_kb: 16_000_000,
            avail_kb: 12_000_000,
            swap_total_kb: 4_000_000,
            swap_free_kb: 4_000_000,
        };
        assert!(!linux_memory_finding(&healthy).is_warn());
        let swapping = Meminfo {
            swap_free_kb: 1_000_000,
            ..healthy
        };
        assert!(linux_memory_finding(&swapping).is_warn());
        assert!(parse_meminfo("garbage").is_none());
    }

    #[test]
    fn mac_memory_parsing() {
        assert_eq!(
            parse_mac_free_percent(
                "The system has 34359738368 (8388608 pages)\nSystem-wide memory free percentage: 45%\n"
            ),
            Some(45)
        );
        assert_eq!(
            parse_mac_swap_used_mb(
                "total = 2048.00M  used = 1536.00M  free = 512.00M  (encrypted)"
            ),
            Some(1536.0)
        );
        assert_eq!(
            parse_mac_swap_used_mb("total = 4.00G  used = 1.50G  free = 2.50G"),
            Some(1536.0)
        );
    }

    #[test]
    fn load_parsing() {
        assert_eq!(parse_load15("6.66 2.46 0.96 13/440 16239\n"), Some(0.96));
        assert_eq!(parse_load15("{ 1.23 1.10 1.00 }"), Some(1.0));
        assert!(load_finding(13.0, 8).is_warn());
        assert!(!load_finding(9.0, 8).is_warn());
    }

    #[test]
    fn etime_formats() {
        assert_eq!(parse_etime("03:04"), Some(184));
        assert_eq!(parse_etime("02:03:04"), Some(7384));
        assert_eq!(parse_etime("1-02:03:04"), Some(93_784));
        assert_eq!(parse_etime("x"), None);
    }

    #[test]
    fn ps_parsing_keeps_spaces_in_commands() {
        let out = "    1       13:41  0.1 13364 Ss   systemd\n  812 2-01:00:00 95.5 2097152 R /Applications/Google Chrome.app/Contents/MacOS/Google Chrome Helper\n";
        let ps = parse_ps(out);
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[1].comm, "Google Chrome Helper");
        assert_eq!(ps[1].secs, 2 * 86_400 + 3600);
    }

    #[test]
    fn runaway_hog_and_zombies() {
        let total = 16_000_000;
        let mut procs = vec![
            proc(10, 7200, 99.0, 500_000, "R", "rust-analyzer"),
            proc(11, 600, 99.0, 500_000, "R", "cargo"), // busy but short-lived
            proc(12, 9000, 5.0, 6_000_000, "S", "java"), // 37% of RAM
            proc(13, 9000, 99.0, 0, "R", "kworker/0:1"), // kernel thread
            proc(99, 9000, 99.0, 100, "R", "maintain"), // this process
        ];
        procs.extend((0..5).map(|i| proc(200 + i, 10, 0.0, 0, "Z", "defunct")));
        let f = process_findings(&procs, total, 99);
        let warns: Vec<&str> = f
            .iter()
            .filter(|f| f.is_warn())
            .map(|f| f.message.as_str())
            .collect();
        assert_eq!(warns.len(), 3, "{warns:?}");
        assert!(
            warns[0].contains("rust-analyzer")
                && !warns[0].contains("cargo")
                && !warns[0].contains("maintain")
        );
        assert!(warns[1].contains("java"));
        assert!(warns[2].starts_with("5 zombie"));

        let calm = process_findings(&[proc(1, 99_999, 1.0, 1000, "S", "systemd")], total, 99);
        assert!(calm.iter().all(|f| !f.is_warn()));
    }

    #[test]
    fn docker_stats() {
        let out = "aircraft-postgres\t0.97%\t56.12MiB / 15.62GiB\t0.35%\nbuild\t180.2%\t2GiB / 15.62GiB\t12.80%\nes\t3.0%\t5GiB / 15.62GiB\t32.00%\n";
        let s = parse_docker_stats(out);
        assert_eq!(s[0].mem, "56.12MiB");
        let f = docker_findings(&s, 0, 0);
        assert!(
            f[0].is_warn() && f[0].message.contains("es (") && !f[0].message.contains("build"),
            "{}",
            f[0].message
        );
        // A CPU burst alone is not a warning.
        assert!(!docker_findings(&s[..2], 0, 0)[0].is_warn());
        let calm = docker_findings(&s[..1], 3, 2);
        assert_eq!(calm.len(), 1);
        assert!(!calm[0].is_warn() && calm[0].message.contains("aircraft-postgres"));
        let piling = docker_findings(&[], 12, 15);
        assert_eq!(piling.iter().filter(|f| f.is_warn()).count(), 2);
    }

    #[test]
    fn ollama_models() {
        let out = "NAME                    ID              SIZE      PROCESSOR    CONTEXT    UNTIL\nqwen2.5-coder:1.5b      d7372fd82851    1.9 GB    100% GPU     4096       4 minutes from now\nllama3:70b              abc             40 GB     100% CPU     8192       Forever\n";
        let m = parse_ollama_ps(out);
        assert_eq!(
            m[0],
            (
                "qwen2.5-coder:1.5b".into(),
                "1.9 GB".into(),
                "4 minutes from now".into()
            )
        );
        assert!(ollama_finding(&m).is_warn());
        assert!(!ollama_finding(&m[..1]).is_warn());
        assert!(
            !ollama_finding(&parse_ollama_ps("NAME ID SIZE PROCESSOR CONTEXT UNTIL\n")).is_warn()
        );
    }

    #[test]
    fn vm_and_distro_parsing() {
        assert_eq!(
            parse_vbox("\"dev box\" {1234-abcd}"),
            Some("dev box".into())
        );
        let bytes: Vec<u8> = "Ubuntu\r\ndocker-desktop\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let text = decode_utf16le(&bytes);
        assert_eq!(other_distros(&text, "Ubuntu"), ["docker-desktop"]);
        assert!(other_distros("Ubuntu\r\n", "Ubuntu").is_empty());
    }

    #[test]
    fn windows_side_findings() {
        let kv = parse_kv(
            "free_kb=26000000\r\ntotal_kb=50000000\r\nvmmem_mb=4350\r\nvm=Win11 Dev|200\r\n",
        );
        let f = windows_findings(&kv);
        assert!(!f[0].is_warn() && f[0].message.contains("WSL is using 4.2 GiB"));
        assert!(f[1].is_warn() && f[1].message.contains("Win11 Dev"));
        let tight = windows_findings(&parse_kv("free_kb=2000000\ntotal_kb=50000000\n"));
        assert!(tight[0].is_warn());
        assert!(windows_findings(&[]).is_empty());
    }

    #[test]
    fn windows_resource_probe_failure_is_a_warning() {
        let findings = windows_resource_findings(Err("returned incomplete output".into()));
        assert_eq!(findings.len(), 1);
        assert!(findings[0].is_warn());
        assert_eq!(findings[0].check, "windows resources probe");
        assert!(findings[0].message.contains("incomplete output"));
    }

    #[test]
    fn windows_resource_probe_requires_memory_data() {
        let findings = windows_resource_findings(Ok("probe_complete=resources\n".into()));
        assert_eq!(findings.len(), 1);
        assert!(findings[0].is_warn());
        assert!(
            findings[0]
                .message
                .contains("required system data is missing")
        );
    }
}
