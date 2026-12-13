//! The worker: a child process which is bound to one CPU and runs the workloads there.
//!
//! It reports to the supervisor with lines on its standard output, so everything it has found
//! is known even if the CPU makes it crash:
//!
//! ```text
//! START <pid> <vector implementation>
//! REF <workload> <unit> <digest>                      a result of the reference mode
//! ERR <seconds> <workload> <unit> <pass> <text>       a wrong result
//! STAT <workload> <units done> <errors>               sent every second
//! FREQ <max kHz> <sum of kHz> <samples>
//! END                                                 the worker has finished its time
//! SKIP <text>                                         the CPU can't be used
//! FATAL <text>                                        the worker can't work at all
//! ```

use crate::sys;
use crate::util::Rng;
use crate::workloads::{self, Workload};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// The worker has finished its time. Wrong results are reported with `ERR` lines.
pub const EXIT_DONE: i32 = 0;
pub const EXIT_FATAL: i32 = 3;
pub const EXIT_SKIP: i32 = 5;

/// The name the errors of building the data are counted under.
pub const SETUP: &str = "setup";
/// The variable which makes a worker misbehave, to show how failures are reported:
/// `corrupt` damages a result now and then, `segv` and `ill` kill the worker with the signal.
pub const INJECT: &str = "CORECHECK_INJECT";

const STAT_PERIOD: Duration = Duration::from_secs(1);
const FREQUENCY_PERIOD: Duration = Duration::from_millis(500);
/// The data is built again after a wrong result. If it can't be built this many times in a
/// row, the worker gives up.
const SETUP_ATTEMPTS: u32 = 5;

pub enum Mode {
    /// Runs every unit once and prints its digest.
    Reference,
    /// Repeats the units for the given time and compares the digests with the reference.
    Test,
}

pub struct Options {
    pub mode: Mode,
    /// `None`: the worker isn't bound to a CPU.
    pub cpu: Option<usize>,
    pub seconds: u64,
    pub seed: u64,
    pub reference: Option<PathBuf>,
}

pub fn run(options: &Options) -> i32 {
    sys::default_interrupt();
    sys::die_with_parent();

    if let Some(cpu) = options.cpu {
        if let Err(reason) = sys::pin_to_cpu(cpu) {
            println!("SKIP {reason}");
            return EXIT_SKIP;
        }
    }
    println!(
        "START {} {}",
        std::process::id(),
        crate::simd::implementation()
            .split(' ')
            .next()
            .unwrap_or("-")
    );

    match options.mode {
        Mode::Reference => reference(options),
        Mode::Test => test(options),
    }
}

fn reference(options: &Options) -> i32 {
    let mut workloads = match workloads::build(options.seed) {
        Ok(workloads) => workloads,
        Err(error) => return fatal(&error),
    };

    for workload in &mut workloads {
        for unit in 0..workload.units() {
            match workload.run(unit) {
                Ok(digest) => println!("REF {} {unit} {digest:016x}", workload.name()),
                Err(error) => {
                    return fatal(&format!("{} unit {unit}: {error}", workload.name()));
                }
            }
        }
    }
    println!("END");

    EXIT_DONE
}

fn fatal(text: &str) -> i32 {
    println!("FATAL {text}");
    EXIT_FATAL
}

fn load_reference(options: &Options) -> Result<HashMap<(String, usize), u64>, String> {
    let path = options
        .reference
        .as_ref()
        .ok_or("the test mode needs --reference")?;
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let mut reference = HashMap::new();

    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let entry = (|| {
            let workload = fields.next()?.to_owned();
            let unit = fields.next()?.parse().ok()?;
            let digest = u64::from_str_radix(fields.next()?, 16).ok()?;
            Some(((workload, unit), digest))
        })();
        let (key, digest) =
            entry.ok_or_else(|| format!("a wrong line of the reference: {line}"))?;
        reference.insert(key, digest);
    }

    Ok(reference)
}

/// The counters of a workload.
#[derive(Default, Clone)]
struct Counter {
    units: u64,
    errors: u64,
}

struct Progress {
    cpu: Option<usize>,
    started: Instant,
    last_stat: Instant,
    last_frequency: Instant,
    max_khz: u64,
    sum_khz: u64,
    samples: u64,
}

impl Progress {
    fn new(cpu: Option<usize>) -> Self {
        let now = Instant::now();

        Self {
            cpu,
            started: now,
            last_stat: now,
            last_frequency: now,
            max_khz: 0,
            sum_khz: 0,
            samples: 0,
        }
    }

    fn seconds(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    fn tick(&mut self, names: &[&'static str], counters: &[Counter], setup: &Counter) {
        if self.last_frequency.elapsed() >= FREQUENCY_PERIOD {
            self.last_frequency = Instant::now();
            if let Some(khz) = self.cpu.and_then(sys::frequency_khz) {
                self.max_khz = self.max_khz.max(khz);
                self.sum_khz += khz;
                self.samples += 1;
            }
        }
        if self.last_stat.elapsed() >= STAT_PERIOD {
            self.report(names, counters, setup);
        }
    }

    fn report(&mut self, names: &[&'static str], counters: &[Counter], setup: &Counter) {
        self.last_stat = Instant::now();
        for (name, counter) in names.iter().zip(counters) {
            println!("STAT {name} {} {}", counter.units, counter.errors);
        }
        if setup.errors > 0 {
            println!("STAT {SETUP} {} {}", setup.units, setup.errors);
        }
        println!("FREQ {} {} {}", self.max_khz, self.sum_khz, self.samples);
    }
}

fn test(options: &Options) -> i32 {
    let reference = match load_reference(options) {
        Ok(reference) => reference,
        Err(error) => return fatal(&error),
    };
    let inject = std::env::var(INJECT).unwrap_or_default();
    // Chooses the results which `corrupt` damages.
    let mut injection = Rng::new(0x1213);
    let limit = Duration::from_secs(options.seconds);
    let mut progress = Progress::new(options.cpu);
    let mut setup = Counter::default();
    let mut workloads: Option<Vec<Box<dyn Workload>>> = None;
    let mut names: Vec<&'static str> = Vec::new();
    let mut counters: Vec<Counter> = Vec::new();
    let mut passes: Vec<usize> = Vec::new();
    let mut failed_setups = 0;

    'time: while progress.started.elapsed() < limit {
        // The data is built at the start and again after every wrong result: a wrong result
        // may be left in the data, and would be counted again and again.
        let Some(current) = workloads.as_mut() else {
            setup.units += 1;
            match workloads::build(options.seed) {
                Ok(built) => {
                    if names.is_empty() {
                        names = built.iter().map(|workload| workload.name()).collect();
                        counters = vec![Counter::default(); built.len()];
                        passes = vec![0; built.len()];
                    }
                    failed_setups = 0;
                    workloads = Some(built);
                }
                Err(error) => {
                    setup.errors += 1;
                    failed_setups += 1;
                    println!("ERR {:.1} {SETUP} 0 0 {error}", progress.seconds());
                    if failed_setups >= SETUP_ATTEMPTS {
                        progress.report(&names, &counters, &setup);
                        return fatal("the data of the workloads can't be built");
                    }
                }
            }
            continue;
        };

        // One wrong result ends the pass over the workloads: the same damaged data would
        // make the next workloads fail as well, and one fault would be counted several times.
        let mut wrong = false;
        for (index, workload) in current.iter_mut().enumerate() {
            if wrong {
                break;
            }
            if progress.started.elapsed() >= limit {
                break 'time;
            }

            let unit = passes[index] % workload.units();
            let pass = passes[index] / workload.units();
            let name = workload.name();
            let mut result = workload.run(unit);

            if inject == "corrupt" && injection.below(90) == 0 {
                result = result.map(|digest| digest ^ 1);
            }
            let failure = match result {
                Err(text) => Some(text),
                Ok(digest) => match reference.get(&(name.to_owned(), unit)) {
                    Some(expected) if *expected == digest => None,
                    Some(expected) => Some(format!(
                        "the digest of the results is {digest:016x}, \
                         the reference CPUs computed {expected:016x}"
                    )),
                    None => Some("the reference has no digest of this unit".to_owned()),
                },
            };

            passes[index] += 1;
            counters[index].units += 1;
            if let Some(text) = failure {
                counters[index].errors += 1;
                wrong = true;
                println!("ERR {:.1} {name} {unit} {pass} {text}", progress.seconds());
            }
            progress.tick(&names, &counters, &setup);

            if options.cpu.is_some() && sys::current_cpu() != options.cpu {
                progress.report(&names, &counters, &setup);
                return fatal("the worker was moved to another CPU");
            }
            match inject.as_str() {
                "segv" if progress.seconds() > 1.5 => sys::kill_self(libc::SIGSEGV),
                "ill" if progress.seconds() > 1.5 => sys::kill_self(libc::SIGILL),
                _ => {}
            }
        }
        if wrong {
            workloads = None;
        }
    }

    progress.report(&names, &counters, &setup);
    println!("END");

    EXIT_DONE
}
