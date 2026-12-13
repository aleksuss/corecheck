//! corecheck: finds CPUs which compute wrong results.
//!
//! The supervisor tests one CPU at a time. For every CPU it starts a worker, a child process
//! bound to that CPU, which repeats verified workloads and reports every wrong result. A
//! worker killed by a signal is counted as a failure of its CPU and replaced with a new one.
//! The results of the workers are compared with a reference computed on the reference CPUs.

// `%` and `chunks_exact` are kept instead of `is_multiple_of` and `as_chunks`, which older
// compilers don't have.
#![allow(clippy::manual_is_multiple_of, clippy::chunks_exact_to_as_chunks)]

mod simd;
mod sys;
mod util;
mod worker;
mod workloads;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

/// The CPUs of the investigated host: the suspected ones and the control ones.
const DEFAULT_CPUS: &str = "8,9,10,11,0,2,4,12,16";
/// A P-core and an E-core of the investigated processor.
const DEFAULT_REFERENCE_CPUS: &str = "0,16";
const DEFAULT_SECONDS: u64 = 600;
const DEFAULT_SEED: u64 = 0x5eed_c0de;
/// A CPU which crashes its worker this many times within one turn isn't tested further.
const MAX_CRASHES_PER_TURN: u32 = 50;
/// How many wrong results of a CPU are listed in the report.
const MAX_DETAILS: usize = 40;

const USAGE: &str = "\
corecheck - per-core CPU correctness check

Tests one CPU at a time: a child process is bound to the CPU with sched_setaffinity(2) and
repeats verified workloads (AVX2 copy and compare of large buffers, LZ4 and zstd with
checksums, JSON, SHA-256/SHA3-256, an ordered map). Every result is compared with the
reference computed on the reference CPUs. A crash of the child is counted as a failure of
the tested CPU.

USAGE:
    corecheck [OPTIONS]

OPTIONS:
    --cpus LIST            CPUs to test, in this order [default: 8,9,10,11,0,2,4,12,16]
                           e.g. 8,10,0-3 or `all` for every CPU of the system
    --reference-cpus LIST  one or two CPUs which compute the reference; two CPUs must
                           agree with each other [default: 0,16]
    --seconds N            test time of a CPU in one round [default: 600]
    --rounds N             how many times the list of CPUs is repeated [default: 1]
    --seed N               seed of the test data [default: 0x5eedc0de]
    --report PATH          file for the report [default: corecheck-report-<UTC time>.txt]
    --no-pin               don't bind the workers to CPUs (to try the tool on other systems;
                           the result says nothing about particular CPUs)
    --self-test            show how a wrong result and a crash are reported, on fake CPUs
    -h, --help             print this text

EXIT STATUS:
    0  every tested CPU passed
    1  at least one CPU failed
    2  the test couldn't be run or was interrupted
";

struct Config {
    cpus: Vec<usize>,
    reference_cpus: Vec<usize>,
    seconds: u64,
    rounds: u32,
    seed: u64,
    report: Option<PathBuf>,
    pin: bool,
    self_test: bool,
    command_line: String,
}

fn parse_number(text: &str) -> Result<u64, String> {
    let parsed = match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse(),
    };

    parsed.map_err(|_| format!("`{text}` isn't a number"))
}

fn all_cpus() -> Result<Vec<usize>, String> {
    let online = sys::read_trimmed("/sys/devices/system/cpu/online")
        .ok_or("the list of the CPUs of the system isn't available, give --cpus a list")?;

    sys::parse_cpu_list(&online)
}

enum Invocation {
    Help,
    Worker(worker::Options),
    Supervisor(Config),
}

fn parse_args(args: &[String]) -> Result<Invocation, String> {
    let mut config = Config {
        cpus: sys::parse_cpu_list(DEFAULT_CPUS)?,
        reference_cpus: sys::parse_cpu_list(DEFAULT_REFERENCE_CPUS)?,
        seconds: DEFAULT_SECONDS,
        rounds: 1,
        seed: DEFAULT_SEED,
        report: None,
        pin: true,
        self_test: false,
        command_line: args.join(" "),
    };
    let mut is_worker = false;
    let mut mode = None;
    let mut worker_cpu = None;
    let mut reference = None;
    let mut iter = args.iter().skip(1);

    while let Some(arg) = iter.next() {
        let mut value = || {
            iter.next()
                .ok_or_else(|| format!("{arg} needs a value"))
                .map(String::as_str)
        };

        match arg.as_str() {
            "-h" | "--help" => return Ok(Invocation::Help),
            "--cpus" => {
                config.cpus = match value()? {
                    "all" => all_cpus()?,
                    list => sys::parse_cpu_list(list)?,
                };
            }
            "--reference-cpus" => {
                config.reference_cpus = sys::parse_cpu_list(value()?)?;
                if config.reference_cpus.len() > 2 {
                    return Err("--reference-cpus takes one or two CPUs".into());
                }
            }
            "--seconds" => config.seconds = parse_number(value()?)?.max(1),
            "--rounds" => config.rounds = parse_number(value()?)?.clamp(1, 1_000_000) as u32,
            "--seed" => config.seed = parse_number(value()?)?,
            "--report" => config.report = Some(PathBuf::from(value()?)),
            "--no-pin" => config.pin = false,
            "--self-test" => config.self_test = true,
            // The options of a worker, which the supervisor starts.
            "--worker" => is_worker = true,
            "--mode" => {
                mode = Some(match value()? {
                    "reference" => worker::Mode::Reference,
                    "test" => worker::Mode::Test,
                    other => return Err(format!("unknown mode `{other}`")),
                });
            }
            "--cpu" => {
                worker_cpu = match value()? {
                    "none" => None,
                    cpu => Some(parse_number(cpu)? as usize),
                };
            }
            "--reference" => reference = Some(PathBuf::from(value()?)),
            other => return Err(format!("unknown option `{other}`, see --help")),
        }
    }

    if is_worker {
        return Ok(Invocation::Worker(worker::Options {
            mode: mode.ok_or("a worker needs --mode")?,
            cpu: worker_cpu,
            seconds: config.seconds,
            seed: config.seed,
            reference,
        }));
    }

    Ok(Invocation::Supervisor(config))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();

    match parse_args(&args) {
        Ok(Invocation::Help) => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Invocation::Worker(options)) => ExitCode::from(worker::run(&options) as u8),
        Ok(Invocation::Supervisor(config)) => match supervise(config) {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                eprintln!("corecheck: {error}");
                ExitCode::from(2)
            }
        },
        Err(error) => {
            eprintln!("corecheck: {error}");
            ExitCode::from(2)
        }
    }
}

// ---------------------------------------------------------------------------------------
// Running a worker
// ---------------------------------------------------------------------------------------

/// How a worker has ended.
enum End {
    /// It has worked for its whole time.
    Completed,
    /// It couldn't be bound to its CPU.
    Skipped(String),
    /// It died or stopped without finishing: a failure of the CPU.
    Crashed(String),
    /// Somebody stopped it: Ctrl-C, `kill` or the OOM killer.
    Stopped(String),
}

struct WorkerRun {
    /// The last counters of the workloads: units done and errors.
    stats: BTreeMap<String, (u64, u64)>,
    /// Wrong results: the seconds since the start of the worker and the description.
    errors: Vec<(f64, String)>,
    references: Vec<(String, usize, u64)>,
    max_khz: u64,
    sum_khz: u64,
    samples: u64,
    vector: Option<String>,
    seconds: f64,
    end: End,
}

struct WorkerRequest<'a> {
    mode: &'a str,
    cpu: Option<usize>,
    seconds: u64,
    seed: u64,
    reference: Option<&'a PathBuf>,
    inject: Option<&'a str>,
}

fn run_worker(request: &WorkerRequest) -> Result<WorkerRun, String> {
    let executable = std::env::current_exe()
        .map_err(|e| format!("the path of the executable is unknown: {e}"))?;
    let mut command = Command::new(executable);

    command
        .arg("--worker")
        .args(["--mode", request.mode])
        .args([
            "--cpu",
            &request
                .cpu
                .map_or_else(|| "none".to_owned(), |cpu| cpu.to_string()),
        ])
        .args(["--seconds", &request.seconds.to_string()])
        .args(["--seed", &request.seed.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(reference) = request.reference {
        command.arg("--reference").arg(reference);
    }
    match request.inject {
        Some(inject) => command.env(worker::INJECT, inject),
        None => command.env_remove(worker::INJECT),
    };

    let started = Instant::now();
    let mut child = command
        .spawn()
        .map_err(|e| format!("a worker can't be started: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .expect("the output of the worker is piped");
    let mut stderr = child
        .stderr
        .take()
        .expect("the errors of the worker are piped");
    // Read in a thread, so a worker which writes a lot there isn't blocked.
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    let mut run = WorkerRun {
        stats: BTreeMap::new(),
        errors: Vec::new(),
        references: Vec::new(),
        max_khz: 0,
        sum_khz: 0,
        samples: 0,
        vector: None,
        seconds: 0.0,
        end: End::Completed,
    };
    let mut ended = false;
    let mut skip = None;
    let mut fatal = None;

    // A line damaged by the tested CPU is ignored: the counters are sent again and again.
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let (kind, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        let mut fields = rest.split(' ');

        match kind {
            "START" => run.vector = fields.nth(1).map(str::to_owned),
            "REF" => {
                let entry = (|| {
                    let workload = fields.next()?.to_owned();
                    let unit = fields.next()?.parse().ok()?;
                    let digest = u64::from_str_radix(fields.next()?, 16).ok()?;
                    Some((workload, unit, digest))
                })();
                run.references.extend(entry);
            }
            "ERR" => {
                let mut parts = rest.splitn(5, ' ');
                let seconds = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
                let workload = parts.next().unwrap_or("?");
                let unit = parts.next().unwrap_or("?");
                let pass = parts.next().unwrap_or("?");
                let text = parts.next().unwrap_or("");
                run.errors.push((
                    seconds,
                    format!("{workload} (unit {unit}, pass {pass}): {text}"),
                ));
            }
            "STAT" => {
                let entry = (|| {
                    let workload = fields.next()?.to_owned();
                    let units = fields.next()?.parse().ok()?;
                    let errors = fields.next()?.parse().ok()?;
                    Some((workload, (units, errors)))
                })();
                run.stats.extend(entry);
            }
            "FREQ" => {
                let mut number = || fields.next().and_then(|field| field.parse().ok());
                if let (Some(max), Some(sum), Some(samples)) = (number(), number(), number()) {
                    (run.max_khz, run.sum_khz, run.samples) = (max, sum, samples);
                }
            }
            "END" => ended = true,
            "SKIP" => skip = Some(rest.to_owned()),
            "FATAL" => fatal = Some(rest.to_owned()),
            _ => {}
        }
    }

    let status = child
        .wait()
        .map_err(|e| format!("waiting for a worker failed: {e}"))?;
    let stderr_text = stderr_reader.join().unwrap_or_default();
    let stderr_tail: String = stderr_text
        .lines()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" | ");

    run.seconds = started.elapsed().as_secs_f64();
    run.end = match (status.signal(), status.code()) {
        (Some(signal), _) if sys::is_external_stop(signal) => End::Stopped(format!(
            "the worker was stopped by {}",
            sys::signal_name(signal)
        )),
        (Some(signal), _) => End::Crashed(format!(
            "the worker was killed by {}",
            sys::signal_name(signal)
        )),
        (None, Some(worker::EXIT_DONE)) if ended => End::Completed,
        (None, Some(worker::EXIT_SKIP)) => {
            End::Skipped(skip.unwrap_or_else(|| "the CPU can't be used".to_owned()))
        }
        (None, Some(worker::EXIT_FATAL)) => End::Crashed(format!(
            "the worker gave up: {}",
            fatal.unwrap_or_else(|| "no reason given".to_owned())
        )),
        (None, code) => End::Crashed(format!(
            "the worker exited abnormally with status {code:?}{}{stderr_tail}",
            if stderr_tail.is_empty() { "" } else { ": " }
        )),
    };

    Ok(run)
}

// ---------------------------------------------------------------------------------------
// The results of a CPU
// ---------------------------------------------------------------------------------------

#[derive(Default)]
struct CpuReport {
    cpu: usize,
    seconds: f64,
    units: BTreeMap<String, u64>,
    errors: BTreeMap<String, u64>,
    crashes: u32,
    details: Vec<String>,
    omitted_details: usize,
    max_khz: u64,
    sum_khz: u64,
    samples: u64,
    skipped: Option<String>,
    stopped: Option<String>,
}

impl CpuReport {
    fn total_units(&self) -> u64 {
        self.units.values().sum()
    }

    fn data_errors(&self) -> u64 {
        self.errors.values().sum()
    }

    fn failures(&self) -> u64 {
        self.data_errors() + u64::from(self.crashes)
    }

    fn verdict(&self) -> &'static str {
        if self.failures() > 0 {
            "FAIL"
        } else if self.total_units() == 0 {
            if self.skipped.is_some() {
                "SKIPPED"
            } else {
                "NOT TESTED"
            }
        } else {
            "PASS"
        }
    }

    fn detail(&mut self, seconds: f64, text: &str) -> String {
        let line = format!("[{seconds:>8.1} s] {text}");

        if self.details.len() < MAX_DETAILS {
            self.details.push(line.clone());
        } else {
            self.omitted_details += 1;
        }

        line
    }

    fn add(&mut self, run: &WorkerRun) -> Vec<String> {
        let offset = self.seconds;
        let mut lines = Vec::new();

        for (workload, (units, errors)) in &run.stats {
            *self.units.entry(workload.clone()).or_default() += units;
            *self.errors.entry(workload.clone()).or_default() += errors;
        }
        // An error reported after the last counters were sent is still an error.
        let counted: u64 = run.stats.values().map(|(_, errors)| errors).sum();
        let reported = run.errors.len() as u64;
        if reported > counted {
            *self.errors.entry("uncounted".to_owned()).or_default() += reported - counted;
        }
        for (seconds, text) in &run.errors {
            lines.push(self.detail(offset + seconds, text));
        }
        self.seconds += run.seconds;
        self.max_khz = self.max_khz.max(run.max_khz);
        self.sum_khz += run.sum_khz;
        self.samples += run.samples;

        lines
    }
}

/// Whether the test goes on after a turn of a CPU.
enum Flow {
    Continue,
    Stop,
}

/// Tests the CPU for the time of one round.
fn test_cpu(
    config: &Config,
    report: &mut CpuReport,
    reference: &PathBuf,
    inject: Option<&str>,
) -> Result<Flow, String> {
    let turn = Instant::now();
    let mut crashes = 0;

    loop {
        let elapsed = turn.elapsed().as_secs();
        if elapsed >= config.seconds {
            return Ok(Flow::Continue);
        }

        let run = run_worker(&WorkerRequest {
            mode: "test",
            cpu: config.pin.then_some(report.cpu),
            seconds: config.seconds - elapsed,
            seed: config.seed,
            reference: Some(reference),
            inject,
        })?;
        for line in report.add(&run) {
            println!("      {line}");
        }

        match run.end {
            End::Completed => return Ok(Flow::Continue),
            End::Skipped(reason) => {
                println!("      skipped: {reason}");
                report.skipped = Some(reason);
                return Ok(Flow::Continue);
            }
            End::Stopped(reason) => {
                println!("      {reason}");
                report.stopped = Some(reason);
                return Ok(Flow::Stop);
            }
            End::Crashed(reason) => {
                report.crashes += 1;
                crashes += 1;
                let line = report.detail(report.seconds, &reason);
                println!("      {line}");
                if crashes >= MAX_CRASHES_PER_TURN {
                    let line = report.detail(
                        report.seconds,
                        "too many crashes: the CPU isn't tested further in this round",
                    );
                    println!("      {line}");
                    return Ok(Flow::Continue);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// The reference
// ---------------------------------------------------------------------------------------

/// Computes the reference on the reference CPUs and stores it in a file for the workers.
/// Returns the path of the file and the description for the report.
fn compute_reference(config: &Config) -> Result<(PathBuf, String), String> {
    let cpus: Vec<Option<usize>> = if config.pin {
        config.reference_cpus.iter().copied().map(Some).collect()
    } else {
        vec![None]
    };
    let name = |cpu: Option<usize>| {
        cpu.map_or_else(
            || "an unbound process".to_owned(),
            |cpu| format!("CPU {cpu}"),
        )
    };
    let mut results: Vec<Vec<(String, usize, u64)>> = Vec::new();

    for cpu in &cpus {
        let run = run_worker(&WorkerRequest {
            mode: "reference",
            cpu: *cpu,
            seconds: 0,
            seed: config.seed,
            reference: None,
            inject: None,
        })?;
        let problem = match run.end {
            End::Completed if !run.references.is_empty() => None,
            End::Completed => Some("it returned nothing".to_owned()),
            End::Skipped(reason) | End::Crashed(reason) | End::Stopped(reason) => Some(reason),
        };
        if let Some(problem) = problem {
            return Err(format!(
                "the reference can't be computed on {}: {problem}\n\
                 choose other CPUs with --reference-cpus",
                name(*cpu)
            ));
        }
        results.push(run.references);
    }

    if let [first, second] = results.as_slice() {
        if first != second {
            let differing: Vec<String> = first
                .iter()
                .zip(second)
                .filter(|(a, b)| a != b)
                .map(|(a, _)| format!("{} unit {}", a.0, a.1))
                .collect();
            return Err(format!(
                "the reference CPUs {} and {} computed different results ({}): one of them \
                 is faulty itself\nchoose other CPUs with --reference-cpus",
                name(cpus[0]),
                name(cpus[1]),
                differing.join(", ")
            ));
        }
    }

    let reference = &results[0];
    let path = std::env::temp_dir().join(format!("corecheck-{}.reference", std::process::id()));
    let text: String = reference
        .iter()
        .map(|(workload, unit, digest)| format!("{workload} {unit} {digest:016x}\n"))
        .collect();
    std::fs::write(&path, text).map_err(|e| format!("writing {}: {e}", path.display()))?;

    let description = match cpus.as_slice() {
        [first, second] => format!(
            "{} and {} computed the same results of {} units independently",
            name(*first),
            name(*second),
            reference.len()
        ),
        _ => format!("{} units computed by {}", reference.len(), name(cpus[0])),
    };

    Ok((path, description))
}

// ---------------------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------------------

fn render(
    config: &Config,
    host: &sys::Host,
    started: &str,
    reference: &str,
    vector: &str,
    reports: &[CpuReport],
    interrupted: bool,
) -> String {
    let mut out = String::new();
    let plan = format!(
        "{} CPU(s) x {} round(s) x {} s, one CPU at a time, the other CPUs aren't loaded by the tool",
        config.cpus.len(),
        config.rounds,
        config.seconds
    );

    let _ = writeln!(
        out,
        "corecheck {} - per-core CPU correctness check",
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(out);
    for (name, value) in [
        ("started (UTC)", started),
        ("host", host.name.as_str()),
        ("CPU model", host.model.as_str()),
        ("microcode", host.microcode.as_str()),
        ("kernel", host.kernel.as_str()),
        ("load average", host.load.as_str()),
        ("command", config.command_line.as_str()),
        ("plan", plan.as_str()),
        ("vector code", vector),
        ("reference", reference),
    ] {
        let _ = writeln!(out, "{name:<14}: {value}");
    }
    let _ = writeln!(out, "{:<14}: 0x{:x}", "seed", config.seed);
    if config.self_test {
        let _ = writeln!(
            out,
            "\nNOTE: --self-test: the CPUs are fake and the failures are injected by the tool itself."
        );
    } else if !config.pin {
        let _ = writeln!(
            out,
            "\nNOTE: --no-pin: the workers weren't bound to CPUs, the numbers of the CPUs are only labels."
        );
    }

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "{:>4} {:>5} {:>4} {:>8} {:>13} {:>9} {:>11} {:>8}  result",
        "CPU", "core", "type", "time, s", "MHz max/avg", "units", "data errors", "crashes",
    );
    for report in reports {
        let topology = sys::Topology::read(report.cpu);
        let frequency = report.sum_khz.checked_div(report.samples).map_or_else(
            || "-".to_owned(),
            |average| format!("{}/{}", report.max_khz / 1000, average / 1000),
        );
        let _ = writeln!(
            out,
            "{:>4} {:>5} {:>4} {:>8.0} {:>13} {:>9} {:>11} {:>8}  {}",
            report.cpu,
            topology.core,
            topology.kind,
            report.seconds,
            frequency,
            report.total_units(),
            report.data_errors(),
            report.crashes,
            report.verdict()
        );
    }

    let _ = writeln!(out, "\nWrong results by workload (errors / units):");
    for report in reports.iter().filter(|report| report.total_units() > 0) {
        let workloads: Vec<String> = report
            .units
            .iter()
            .map(|(workload, units)| {
                format!(
                    "{workload} {}/{units}",
                    report.errors.get(workload).copied().unwrap_or(0)
                )
            })
            .chain(
                report
                    .errors
                    .iter()
                    .filter(|(workload, _)| !report.units.contains_key(*workload))
                    .map(|(workload, errors)| format!("{workload} {errors}")),
            )
            .collect();
        let _ = writeln!(out, "  CPU {:>3}: {}", report.cpu, workloads.join(", "));
    }

    for report in reports {
        let notes = report.skipped.iter().chain(&report.stopped);
        if report.details.is_empty() && notes.clone().next().is_none() {
            continue;
        }
        let topology = sys::Topology::read(report.cpu);
        let _ = writeln!(
            out,
            "\nCPU {} (core {}, threads of the core: {}), time is the test time of this CPU:",
            report.cpu, topology.core, topology.siblings
        );
        for note in notes {
            let _ = writeln!(out, "  {note}");
        }
        for detail in &report.details {
            let _ = writeln!(out, "  {detail}");
        }
        if report.omitted_details > 0 {
            let _ = writeln!(out, "  ... and {} more", report.omitted_details);
        }
    }

    let list = |verdict: &str| {
        let cpus: Vec<String> = reports
            .iter()
            .filter(|report| report.verdict() == verdict)
            .map(|report| report.cpu.to_string())
            .collect();
        if cpus.is_empty() {
            "none".to_owned()
        } else {
            cpus.join(", ")
        }
    };
    let _ = writeln!(out, "\nSUMMARY");
    let _ = writeln!(out, "  failed CPUs:     {}", list("FAIL"));
    let _ = writeln!(out, "  passed CPUs:     {}", list("PASS"));
    let untested: Vec<&CpuReport> = reports
        .iter()
        .filter(|report| !matches!(report.verdict(), "PASS" | "FAIL"))
        .collect();
    if !untested.is_empty() {
        let cpus: Vec<String> = untested
            .iter()
            .map(|report| report.cpu.to_string())
            .collect();
        let _ = writeln!(out, "  not tested CPUs: {}", cpus.join(", "));
    }
    if interrupted {
        let _ = writeln!(out, "  The test was interrupted: the results are partial.");
    }
    let _ = writeln!(
        out,
        "\n  Every CPU ran the same deterministic single-threaded program on the same data.\n  \
         The only difference between the rows is the CPU the process was bound to, so wrong\n  \
         results or crashes which appear only on some CPUs are produced by these CPUs.\n  \
         A CPU which passed isn't proven healthy: rare faults need a longer test."
    );

    out
}

// ---------------------------------------------------------------------------------------
// The supervisor
// ---------------------------------------------------------------------------------------

fn supervise(mut config: Config) -> Result<u8, String> {
    sys::ignore_interrupt();

    // The fake CPUs of the self-test: a healthy one, one with wrong results, two which crash.
    let injections: Vec<Option<&str>> = if config.self_test {
        config.pin = false;
        config.cpus = vec![0, 1, 2, 3];
        config.rounds = 1;
        config.seconds = config.seconds.min(6);
        vec![None, Some("corrupt"), Some("segv"), Some("ill")]
    } else {
        vec![None; config.cpus.len()]
    };

    let host = sys::Host::read();
    let (started, file_suffix) = sys::utc_now();

    println!(
        "corecheck {}: {} on {}",
        env!("CARGO_PKG_VERSION"),
        host.model,
        host.name
    );
    println!("computing the reference ...");
    let (reference_path, reference) = compute_reference(&config)?;
    println!("reference: {reference}");

    let mut reports: Vec<CpuReport> = config
        .cpus
        .iter()
        .map(|cpu| CpuReport {
            cpu: *cpu,
            ..Default::default()
        })
        .collect();
    let mut interrupted = false;
    let mut failure = None;

    'rounds: for round in 1..=config.rounds {
        for (index, inject) in injections.iter().enumerate() {
            let report = &mut reports[index];
            let topology = sys::Topology::read(report.cpu);

            println!(
                "round {round}/{}: CPU {} (core {}, type {}): testing for {} s ...",
                config.rounds, report.cpu, topology.core, topology.kind, config.seconds
            );
            match test_cpu(&config, report, &reference_path, *inject) {
                Ok(Flow::Continue) => println!(
                    "   -> {}: {} data errors, {} crashes in total",
                    report.verdict(),
                    report.data_errors(),
                    report.crashes
                ),
                Ok(Flow::Stop) => {
                    interrupted = true;
                    break 'rounds;
                }
                Err(error) => {
                    failure = Some(error);
                    break 'rounds;
                }
            }
        }
    }
    let _ = std::fs::remove_file(&reference_path);

    let text = render(
        &config,
        &host,
        &started,
        &reference,
        crate::simd::implementation(),
        &reports,
        interrupted,
    );
    println!("\n{}\n{text}", "=".repeat(78));

    let path = config
        .report
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("corecheck-report-{file_suffix}.txt")));
    match std::fs::write(&path, &text) {
        Ok(()) => println!("The report is saved to {}", path.display()),
        Err(error) => eprintln!(
            "corecheck: the report isn't saved to {}: {error}",
            path.display()
        ),
    }

    if let Some(error) = failure {
        return Err(error);
    }

    let failed = reports.iter().any(|report| report.verdict() == "FAIL");
    if config.self_test {
        let verdicts: Vec<&str> = reports.iter().map(CpuReport::verdict).collect();
        let expected = ["PASS", "FAIL", "FAIL", "FAIL"];
        let detected = verdicts == expected
            && reports[1].data_errors() > 0
            && reports[2].crashes > 0
            && reports[3].crashes > 0;

        println!(
            "self-test: {}",
            if detected {
                "ok: the healthy run passed, the wrong results and the crashes were counted"
            } else {
                "FAILED: the injected failures weren't reported as expected"
            }
        );
        return Ok(if detected { 0 } else { 2 });
    }

    Ok(if interrupted {
        2
    } else if failed {
        1
    } else {
        0
    })
}
