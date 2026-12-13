//! The operating system: the affinity of a process, signals and the description of the host.

use std::fs;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn read_trimmed(path: &str) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
}

/// Parses a list of CPUs like `0-3,8,10-11`.
pub fn parse_cpu_list(text: &str) -> Result<Vec<usize>, String> {
    let mut cpus = Vec::new();

    for part in text
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let number = |text: &str| {
            text.trim()
                .parse::<usize>()
                .map_err(|_| format!("`{text}` isn't a CPU number"))
        };
        let (first, last) = match part.split_once('-') {
            Some((first, last)) => (number(first)?, number(last)?),
            None => (number(part)?, number(part)?),
        };
        if first > last {
            return Err(format!("`{part}` isn't a range of CPUs"));
        }
        for cpu in first..=last {
            if !cpus.contains(&cpu) {
                cpus.push(cpu);
            }
        }
    }
    if cpus.is_empty() {
        return Err("the list of CPUs is empty".into());
    }

    Ok(cpus)
}

/// Binds the process to the CPU with `sched_setaffinity` and checks that it runs there.
#[cfg(target_os = "linux")]
pub fn pin_to_cpu(cpu: usize) -> Result<(), String> {
    if cpu >= libc::CPU_SETSIZE as usize {
        return Err(format!("CPU {cpu} is above the limit of the affinity mask"));
    }

    // SAFETY: a zeroed `cpu_set_t` is an empty set, `cpu` is within the set, and the set
    // passed to the kernel has the size given to it.
    let result = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set)
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        return Err(format!(
            "sched_setaffinity to CPU {cpu} failed: {error}{}",
            pin_hint(cpu)
        ));
    }

    // The kernel has moved the thread before the call returned.
    match current_cpu() {
        Some(current) if current == cpu => Ok(()),
        current => Err(format!(
            "the process is bound to CPU {cpu}, but runs on {current:?}"
        )),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn pin_to_cpu(_cpu: usize) -> Result<(), String> {
    Err(
        "binding a process to a CPU is implemented for Linux only; use --no-pin to try the tool"
            .into(),
    )
}

/// Why the CPU can't be used, if the reason is visible.
#[cfg(target_os = "linux")]
fn pin_hint(cpu: usize) -> String {
    let directory = format!("/sys/devices/system/cpu/cpu{cpu}");

    if !std::path::Path::new(&directory).exists() {
        return format!(": the system has no CPU {cpu}");
    }
    if read_trimmed(&format!("{directory}/online")).as_deref() == Some("0") {
        return format!(": CPU {cpu} is offline, bring it back with `echo 1 > {directory}/online`");
    }

    ": the CPU isn't in the set allowed for this process (cpuset of a container or of a cgroup?)"
        .into()
}

/// The CPU the calling thread runs on.
#[cfg(target_os = "linux")]
pub fn current_cpu() -> Option<usize> {
    // SAFETY: the call has no arguments and no side effects.
    let cpu = unsafe { libc::sched_getcpu() };

    usize::try_from(cpu).ok()
}

#[cfg(not(target_os = "linux"))]
pub fn current_cpu() -> Option<usize> {
    None
}

/// Makes the kernel kill the process if its parent dies, so a worker never outlives the tool.
pub fn die_with_parent() {
    #[cfg(target_os = "linux")]
    // SAFETY: the call only sets an attribute of the calling process.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
    }
}

/// Makes the process ignore Ctrl-C: the supervisor has to print the report after its worker
/// is interrupted.
pub fn ignore_interrupt() {
    // SAFETY: the disposition of a signal is changed to a predefined one.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
}

/// Restores the default reaction to Ctrl-C, which a worker inherits as "ignore".
pub fn default_interrupt() {
    // SAFETY: the disposition of a signal is changed to a predefined one.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
    }
}

/// Kills the calling process with the signal. Used to demonstrate how a crash is counted.
pub fn kill_self(signal: i32) -> ! {
    // SAFETY: the default disposition of these signals is to kill the process.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
    std::process::abort()
}

pub fn signal_name(signal: i32) -> String {
    let name = match signal {
        libc::SIGSEGV => "SIGSEGV (invalid memory access)",
        libc::SIGILL => "SIGILL (illegal instruction)",
        libc::SIGBUS => "SIGBUS (bus error)",
        libc::SIGFPE => "SIGFPE (arithmetic error)",
        libc::SIGABRT => "SIGABRT (abort)",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGKILL => "SIGKILL",
        libc::SIGINT => "SIGINT",
        libc::SIGTERM => "SIGTERM",
        _ => return format!("signal {signal}"),
    };

    name.to_owned()
}

/// Whether the signal means that somebody stopped the worker, not that it crashed.
pub fn is_external_stop(signal: i32) -> bool {
    matches!(
        signal,
        libc::SIGINT | libc::SIGTERM | libc::SIGKILL | libc::SIGHUP
    )
}

/// What is known about the machine, for the header of the report.
pub struct Host {
    pub name: String,
    pub model: String,
    pub microcode: String,
    pub kernel: String,
    pub load: String,
}

impl Host {
    pub fn read() -> Self {
        let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let field = |name: &str| {
            cpuinfo
                .lines()
                .find(|line| line.starts_with(name))
                .and_then(|line| line.split_once(':'))
                .map_or_else(
                    || "unknown".to_owned(),
                    |(_, value)| value.trim().to_owned(),
                )
        };
        let file = |path: &str| read_trimmed(path).unwrap_or_else(|| "unknown".to_owned());

        Self {
            name: file("/proc/sys/kernel/hostname"),
            model: field("model name"),
            microcode: field("microcode"),
            kernel: file("/proc/sys/kernel/osrelease"),
            load: file("/proc/loadavg"),
        }
    }
}

/// The place of a CPU in the processor.
pub struct Topology {
    pub core: String,
    /// `P` or `E` on a hybrid processor.
    pub kind: &'static str,
    pub siblings: String,
}

impl Topology {
    pub fn read(cpu: usize) -> Self {
        let directory = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
        let unknown = || "-".to_owned();
        let listed = |path: &str| {
            read_trimmed(path)
                .and_then(|list| parse_cpu_list(&list).ok())
                .is_some_and(|cpus| cpus.contains(&cpu))
        };
        let kind = if listed("/sys/devices/cpu_core/cpus") {
            "P"
        } else if listed("/sys/devices/cpu_atom/cpus") {
            "E"
        } else {
            "-"
        };

        Self {
            core: read_trimmed(&format!("{directory}/core_id")).unwrap_or_else(unknown),
            kind,
            siblings: read_trimmed(&format!("{directory}/thread_siblings_list"))
                .unwrap_or_else(unknown),
        }
    }
}

/// The CPUs which are threads of the same core as `cpu`, the CPU itself included.
pub fn siblings(cpu: usize) -> Vec<usize> {
    read_trimmed(&format!(
        "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
    ))
    .and_then(|list| parse_cpu_list(&list).ok())
    .filter(|cpus| cpus.contains(&cpu))
    .unwrap_or_else(|| vec![cpu])
}

/// The temperature of the processor package in thousandths of a degree Celsius.
pub fn package_temperature() -> Option<u64> {
    static SENSOR: OnceLock<Option<String>> = OnceLock::new();

    let sensor = SENSOR.get_or_init(|| {
        let zones = fs::read_dir("/sys/class/thermal").ok()?;

        zones
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|zone| {
                read_trimmed(&zone.join("type").to_string_lossy()).as_deref()
                    == Some("x86_pkg_temp")
            })
            .map(|zone| zone.join("temp").to_string_lossy().into_owned())
    });

    read_trimmed(sensor.as_ref()?)?.parse().ok()
}

/// The current frequency of the CPU in kHz.
pub fn frequency_khz(cpu: usize) -> Option<u64> {
    read_trimmed(&format!(
        "/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq"
    ))?
    .parse()
    .ok()
}

/// The current time as `YYYY-MM-DD hh:mm:ss` in UTC, and as a suffix for a file name.
pub fn utc_now() -> (String, String) {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    let (hour, minute, second) = (seconds % 86_400 / 3600, seconds % 3600 / 60, seconds % 60);

    (
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"),
        format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}"),
    )
}

/// The date of a day counted from 1970-01-01 (the algorithm of Howard Hinnant).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::{civil_from_days, parse_cpu_list};

    #[test]
    fn cpu_lists_are_parsed() {
        assert_eq!(parse_cpu_list("8,9,10-11, 0").unwrap(), [8, 9, 10, 11, 0]);
        assert_eq!(parse_cpu_list("0-3,2").unwrap(), [0, 1, 2, 3]);
        assert_eq!(parse_cpu_list("16-31").unwrap().len(), 16);
        for wrong in ["", "a", "3-1", "1-", "-"] {
            assert!(parse_cpu_list(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn days_are_converted_to_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(59), (1970, 3, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        assert_eq!(civil_from_days(20_800), (2026, 12, 13));
    }
}
