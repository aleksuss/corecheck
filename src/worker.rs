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
//! FREQ <max kHz> <sum of kHz> <samples> <max temperature, m°C> <busy ms>
//! END                                                 the worker has finished its time
//! SKIP <text>                                         the CPU can't be used
//! FATAL <text>                                        the worker can't work at all
//! ```

use crate::sys;
use crate::util::Rng;
use crate::workloads::{self, BuildOptions, Workload};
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
const SAMPLE_PERIOD: Duration = Duration::from_millis(500);
/// The data is built again after a wrong result. If it can't be built this many times in a
/// row, the worker gives up.
const SETUP_ATTEMPTS: u32 = 5;

/// The bursts of work of the bursty pace, in milliseconds.
const BURST_MS: (f64, f64) = (0.5, 50.0);
/// The sleeps between the bursts of the bursty pace, in milliseconds.
const SLEEP_MS: (f64, f64) = (1.0, 100.0);

pub enum Mode {
    /// Runs every unit once and prints its digest.
    Reference,
    /// Repeats the units for the given time and compares the digests with the reference.
    Test,
}

/// How the work is spread over the time.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pace {
    /// Without pauses: the core stays at one frequency and voltage.
    Continuous,
    /// Random bursts of 0.5-50 ms with sleeps of 1-100 ms: the core keeps leaving its idle
    /// states and changing its frequency and voltage, as under a service.
    Bursty,
    /// Bursts with sleeps which keep the CPU busy for this share of the time, in percent.
    Duty(u32),
}

impl Pace {
    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "continuous" => Ok(Self::Continuous),
            "bursty" => Ok(Self::Bursty),
            _ => text
                .strip_prefix("duty:")
                .and_then(|percent| percent.parse().ok())
                .filter(|percent| (1..=100).contains(percent))
                .map(Self::Duty)
                .ok_or_else(|| format!("unknown pace `{text}`")),
        }
    }

    pub fn argument(self) -> String {
        match self {
            Self::Continuous => "continuous".to_owned(),
            Self::Bursty => "bursty".to_owned(),
            Self::Duty(percent) => format!("duty:{percent}"),
        }
    }
}

pub struct Options {
    pub mode: Mode,
    /// `None`: the worker isn't bound to a CPU.
    pub cpu: Option<usize>,
    pub seconds: u64,
    pub seed: u64,
    pub reference: Option<PathBuf>,
    pub pace: Pace,
    /// The directory of the database of the `memtable` workload, if it is run.
    pub memtable_dir: Option<PathBuf>,
}

impl Options {
    fn build(&self) -> BuildOptions {
        BuildOptions {
            memtable_dir: self.memtable_dir.clone(),
        }
    }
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
    let mut workloads = match workloads::build(options.seed, &options.build()) {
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

// ---------------------------------------------------------------------------------------
// The pace of the work
// ---------------------------------------------------------------------------------------

/// What the worker does next.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// Runs the unit of the workload.
    Run(usize, usize),
    Sleep(Duration),
}

/// A burst of work which is going on.
struct Burst {
    started: Instant,
    end: Instant,
    /// Whether a unit was run in the burst.
    worked: bool,
}

/// Chooses the units and the pauses between them.
struct Pacer {
    pace: Pace,
    rng: Rng,
    /// The next workload of the sequential order.
    cursor: usize,
    /// How many times every unit of every workload was run.
    runs: Vec<Vec<u64>>,
    /// How long the units take, once they were run.
    costs: Vec<Vec<Option<Duration>>>,
    burst: Option<Burst>,
}

impl Pacer {
    fn new(pace: Pace, units: &[usize], seed: u64) -> Self {
        Self {
            pace,
            rng: Rng::new(seed),
            cursor: 0,
            runs: units.iter().map(|units| vec![0; *units]).collect(),
            costs: units.iter().map(|units| vec![None; *units]).collect(),
            burst: None,
        }
    }

    /// A number between the bounds, with every order of magnitude equally likely.
    fn log_uniform(&mut self, (low, high): (f64, f64)) -> f64 {
        let fraction = (self.rng.next() >> 11) as f64 / (1u64 << 53) as f64;

        low * (high / low).powf(fraction)
    }

    /// The workloads in turn, each with its next unit: every unit gets the same share.
    fn sequential(&mut self) -> Step {
        let workload = self.cursor;
        let done: u64 = self.runs[workload].iter().sum();
        let unit = (done % self.runs[workload].len() as u64) as usize;

        self.cursor = (self.cursor + 1) % self.runs.len();

        Step::Run(workload, unit)
    }

    fn next(&mut self, now: Instant) -> Step {
        // The bursts are filled with units of a known duration, so first every unit is run
        // once, in the sequential order.
        let measured = self.costs.iter().flatten().all(Option::is_some);
        if self.pace == Pace::Continuous || !measured {
            return self.sequential();
        }

        if self.burst.is_none() {
            let length = Duration::from_secs_f64(self.log_uniform(BURST_MS) / 1000.0);
            self.burst = Some(Burst {
                started: now,
                end: now + length,
                worked: false,
            });
        }
        let burst = self.burst.as_mut().expect("a burst is going on");
        let left = burst.end.saturating_duration_since(now);
        // The units which fit, with their durations in microseconds.
        let fitting: Vec<(usize, usize, u64)> = self
            .costs
            .iter()
            .enumerate()
            .flat_map(|(workload, costs)| {
                costs.iter().enumerate().filter_map(move |(unit, cost)| {
                    cost.filter(|cost| *cost <= left)
                        .map(|cost| (workload, unit, (cost.as_micros() as u64).max(1)))
                })
            })
            .collect();

        if !fitting.is_empty() {
            burst.worked = true;
            // A unit is chosen in proportion to its duration: the time is shared evenly
            // between the units, and the short ones don't crowd out the long ones.
            let total: u64 = fitting.iter().map(|(_, _, cost)| cost).sum();
            let mut point = self.rng.next() % total;
            for (workload, unit, cost) in fitting {
                if point < cost {
                    return Step::Run(workload, unit);
                }
                point -= cost;
            }
            unreachable!("the point is below the sum of the durations");
        }
        if !burst.worked {
            // The burst is shorter than any unit: the shortest unit is the burst.
            burst.worked = true;
            burst.end = now;
            let (workload, unit) = self
                .costs
                .iter()
                .enumerate()
                .flat_map(|(workload, costs)| {
                    costs
                        .iter()
                        .enumerate()
                        .map(move |(unit, cost)| (*cost, workload, unit))
                })
                .min()
                .map(|(_, workload, unit)| (workload, unit))
                .expect("there are units");
            return Step::Run(workload, unit);
        }

        let worked = now.saturating_duration_since(burst.started);
        self.burst = None;
        Step::Sleep(match self.pace {
            Pace::Continuous => Duration::ZERO,
            Pace::Bursty => Duration::from_secs_f64(self.log_uniform(SLEEP_MS) / 1000.0),
            Pace::Duty(percent) => worked * (100 - percent.min(100)) / percent.clamp(1, 100),
        })
    }

    /// Records a run of the unit. Returns how many times it was run before.
    fn record(&mut self, workload: usize, unit: usize, took: Duration) -> u64 {
        let cost = &mut self.costs[workload][unit];
        // The duration changes with the frequency of the core: the estimate follows it.
        *cost = Some(cost.map_or(took, |cost| (cost * 3 + took) / 4));
        self.runs[workload][unit] += 1;

        self.runs[workload][unit] - 1
    }
}

// ---------------------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------------------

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
    last_sample: Instant,
    max_khz: u64,
    sum_khz: u64,
    samples: u64,
    max_temperature: u64,
    busy: Duration,
}

impl Progress {
    fn new(cpu: Option<usize>) -> Self {
        let now = Instant::now();

        Self {
            cpu,
            started: now,
            last_stat: now,
            last_sample: now,
            max_khz: 0,
            sum_khz: 0,
            samples: 0,
            max_temperature: 0,
            busy: Duration::ZERO,
        }
    }

    fn seconds(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// Samples the frequency and the temperature. Called right after a unit, so the
    /// frequency is the one the unit ran at.
    fn sample(&mut self) {
        if self.last_sample.elapsed() < SAMPLE_PERIOD {
            return;
        }
        self.last_sample = Instant::now();
        if let Some(khz) = self.cpu.and_then(sys::frequency_khz) {
            self.max_khz = self.max_khz.max(khz);
            self.sum_khz += khz;
            self.samples += 1;
        }
        if let Some(temperature) = sys::package_temperature() {
            self.max_temperature = self.max_temperature.max(temperature);
        }
    }

    fn report_if_due(&mut self, names: &[&'static str], counters: &[Counter], setup: &Counter) {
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
        println!(
            "FREQ {} {} {} {} {}",
            self.max_khz,
            self.sum_khz,
            self.samples,
            self.max_temperature,
            self.busy.as_millis()
        );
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
    let mut pacer: Option<Pacer> = None;
    let mut failed_setups = 0;

    while progress.started.elapsed() < limit {
        // The data is built at the start and again after every wrong result: a wrong result
        // may be left in the data, and would be counted again and again.
        let (Some(current), Some(pacer)) = (workloads.as_mut(), pacer.as_mut()) else {
            // The previous database of the `memtable` workload is closed before the new one
            // is opened.
            workloads = None;
            setup.units += 1;
            match workloads::build(options.seed, &options.build()) {
                Ok(built) => {
                    if pacer.is_none() {
                        let units: Vec<usize> =
                            built.iter().map(|workload| workload.units()).collect();
                        names = built.iter().map(|workload| workload.name()).collect();
                        counters = vec![Counter::default(); built.len()];
                        // The order of the units differs between the workers.
                        let seed = options.seed
                            ^ u64::from(std::process::id()).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        pacer = Some(Pacer::new(options.pace, &units, seed));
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

        let (index, unit) = match pacer.next(Instant::now()) {
            Step::Run(index, unit) => (index, unit),
            Step::Sleep(pause) => {
                let left = limit.saturating_sub(progress.started.elapsed());
                std::thread::sleep(pause.min(left));
                progress.report_if_due(&names, &counters, &setup);
                continue;
            }
        };
        let workload = &mut current[index];
        let name = workload.name();
        let started = Instant::now();
        let mut result = workload.run(unit);
        let took = started.elapsed();
        let pass = pacer.record(index, unit, took);

        progress.busy += took;
        progress.sample();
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

        counters[index].units += 1;
        if let Some(text) = failure {
            counters[index].errors += 1;
            println!("ERR {:.1} {name} {unit} {pass} {text}", progress.seconds());
            workloads = None;
        }
        progress.report_if_due(&names, &counters, &setup);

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

    progress.report(&names, &counters, &setup);
    println!("END");

    EXIT_DONE
}

#[cfg(test)]
mod tests {
    use super::{Pace, Pacer, Step};
    use std::time::{Duration, Instant};

    /// Three workloads with units which take 1, 10 and 100 ms.
    const UNITS: [usize; 3] = [2, 1, 3];
    const COSTS: [u64; 3] = [1, 10, 100];

    fn measure(pacer: &mut Pacer, now: Instant) {
        // Every unit is run once in the sequential order before the bursts begin.
        for _ in 0..UNITS.iter().sum::<usize>() * 2 {
            if pacer.costs.iter().flatten().all(Option::is_some) {
                break;
            }
            let Step::Run(workload, unit) = pacer.next(now) else {
                panic!("a pause before the units are measured");
            };
            pacer.record(workload, unit, Duration::from_millis(COSTS[workload]));
        }
        assert!(pacer.costs.iter().flatten().all(Option::is_some));
    }

    #[test]
    fn paces_are_parsed() {
        for pace in [
            Pace::Continuous,
            Pace::Bursty,
            Pace::Duty(1),
            Pace::Duty(100),
        ] {
            assert_eq!(Pace::parse(&pace.argument()), Ok(pace));
        }
        for wrong in ["", "duty", "duty:0", "duty:101", "duty:x", "fast"] {
            assert!(Pace::parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn continuous_pace_runs_every_unit_equally() {
        let mut pacer = Pacer::new(Pace::Continuous, &UNITS, 1);
        let now = Instant::now();

        for _ in 0..UNITS.len() * 6 {
            let Step::Run(workload, unit) = pacer.next(now) else {
                panic!("the continuous pace has no pauses");
            };
            pacer.record(workload, unit, Duration::from_millis(1));
        }
        assert_eq!(pacer.runs, [vec![3, 3], vec![6], vec![2, 2, 2]]);
    }

    #[test]
    fn bursts_are_filled_with_units_which_fit_and_end_with_a_sleep() {
        let mut pacer = Pacer::new(Pace::Bursty, &UNITS, 7);
        let mut now = Instant::now();
        measure(&mut pacer, now);

        let (mut bursts, mut work, mut sleep) = (0, Duration::ZERO, Duration::ZERO);
        let mut in_burst = Duration::ZERO;
        while bursts < 2000 {
            match pacer.next(now) {
                Step::Run(workload, unit) => {
                    let cost = Duration::from_millis(COSTS[workload]);
                    // A unit which doesn't fit into the burst is run only as the whole
                    // burst, and then it is the shortest one.
                    if in_burst.is_zero() {
                        assert!(cost <= Duration::from_millis(50));
                    } else {
                        assert!(in_burst + cost <= Duration::from_millis(50));
                    }
                    pacer.record(workload, unit, cost);
                    now += cost;
                    in_burst += cost;
                    work += cost;
                }
                Step::Sleep(pause) => {
                    assert!(!in_burst.is_zero(), "a sleep without work before it");
                    assert!(
                        pause >= Duration::from_millis(1) && pause <= Duration::from_millis(100),
                        "{pause:?}"
                    );
                    now += pause;
                    sleep += pause;
                    in_burst = Duration::ZERO;
                    bursts += 1;
                }
            }
        }
        // The 100 ms units never fit into a burst of at most 50 ms.
        assert_eq!(pacer.runs[2], [1, 1, 1]);
        assert!(pacer.runs[0].iter().all(|runs| *runs > 100));
        assert!(pacer.runs[1][0] > 100);
        assert!(work > Duration::from_secs(1) && sleep > Duration::from_secs(1));
    }

    #[test]
    fn duty_pace_keeps_the_share_of_work() {
        for percent in [25u32, 50, 100] {
            let mut pacer = Pacer::new(Pace::Duty(percent), &UNITS, 3);
            let mut now = Instant::now();
            measure(&mut pacer, now);

            let (mut work, mut sleep) = (Duration::ZERO, Duration::ZERO);
            for _ in 0..20_000 {
                match pacer.next(now) {
                    Step::Run(workload, unit) => {
                        let cost = Duration::from_millis(COSTS[workload]);
                        pacer.record(workload, unit, cost);
                        now += cost;
                        work += cost;
                    }
                    Step::Sleep(pause) => {
                        now += pause;
                        sleep += pause;
                    }
                }
            }
            let share = work.as_secs_f64() / (work + sleep).as_secs_f64() * 100.0;
            assert!(
                (share - f64::from(percent)).abs() < 3.0,
                "{percent}%: {share:.1}%"
            );
        }
    }
}
