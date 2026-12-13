# corecheck

A per-core CPU correctness check. It answers one question: **does a particular CPU of this
machine compute wrong results while the other CPUs compute right ones?**

It was written for a host with a 13th Gen Intel Core i9-13900, where a service crashed and
decoded corrupted data only while it ran on two particular cores. The tool repeats what the
service was doing when it failed, on one CPU at a time, and verifies every result.

## How it works

- The tool tests **one CPU at a time**. Nothing else is started by the tool, so the tested
  core can reach its highest turbo frequency. The frequency it actually ran at is measured
  and printed.
- For every CPU a **child process** is started and bound to that CPU with
  `sched_setaffinity(2)`. The child checks with `sched_getcpu(3)` that it runs there.
- The child repeats verified workloads for the given time:

  | workload | what is executed | what is verified |
  |---|---|---|
  | `memory` | copies of a 32 MiB buffer with AVX2 loads and stores, with `rep movsb` and with the `memcpy` of libc; compares with AVX2 `vpcmpeqb`/`vpmovmskb` and with `memcmp` | the copy equals the source; a single flipped bit is found at exactly its offset |
  | `lz4` | compression and decompression of LZ4 frames (liblz4 1.10, linked blocks, content checksum) | the checksum of the frame, the decompressed bytes, the compressed bytes |
  | `zstd` | compression and decompression with zstd 1.6 (level 3, checksum) | the same |
  | `json` | parsing of JSON documents of 0.7-2.9 MB and writing them back (`serde_json`) | the document is parsed, the bytes written back equal the document |
  | `hash` | SHA-256 and SHA3-256 of 4 MiB | two runs give the same hash; the implementations are checked against FIPS test vectors |
  | `ordered-map` | 60 000 inserts, lookups and removals in an ordered map with 32-byte keys | every key is found, the order of the keys |

- Every result is also compared with a **reference**: digests of the same computations made
  on the reference CPUs before the test. By default two reference CPUs are used, a P-core
  and an E-core, and they have to agree with each other.
- A child **killed by a signal** (`SIGSEGV`, `SIGILL`, `SIGBUS`, ...) is counted as a failure
  of the CPU it was bound to, and a new child continues the test of that CPU. What the child
  had reported before it died is kept.
- The program, the input data and the order of the work are identical for every CPU. The
  only thing that differs between the rows of the report is the CPU.

## Build

The result is one static binary (musl), which runs on Alpine and on any other x86-64 Linux.
One command, with Docker, from the directory of this README:

```sh
docker run --rm -v "$PWD":/src -w /src rust:alpine \
  sh -c 'apk add --no-cache build-base >/dev/null && cargo build --release --locked'
```

The binary is `target/release/corecheck`. To check that it is static:
`file target/release/corecheck` prints `static-pie linked` or `statically linked`.

`build-base` gives the C compiler for liblz4 and zstd, whose sources come with the crates.

## Run

Run the binary on the host itself, not in a container with a restricted CPU set, as a user
who may use every CPU (root is the simplest).

```sh
# the default: CPUs 8,9,10,11 (suspected) and 0,2,4,12,16 (control), 10 minutes each
./target/release/corecheck

# a long run for a ticket: the two worst CPUs and two control ones, an hour each, three rounds
./target/release/corecheck --cpus 8,10,0,16 --seconds 3600 --rounds 3

# every CPU of the machine, 5 minutes each
./target/release/corecheck --cpus all --seconds 300
```

| option | meaning | default |
|---|---|---|
| `--cpus LIST` | CPUs to test, in this order; `8,10,0-3` or `all` | `8,9,10,11,0,2,4,12,16` |
| `--reference-cpus LIST` | one or two CPUs which compute the reference | `0,16` |
| `--seconds N` | test time of a CPU in one round | `600` |
| `--rounds N` | how many times the list of CPUs is repeated | `1` |
| `--seed N` | seed of the test data | `0x5eedc0de` |
| `--report PATH` | file for the report | `corecheck-report-<UTC time>.txt` |
| `--self-test` | shows how failures are reported, see below | |

Before the run:

- **All tested CPUs have to be online.** A CPU which was taken offline is reported as
  `SKIPPED` with the command which brings it back
  (`echo 1 > /sys/devices/system/cpu/cpuN/online`).
- **Stop other load if you can.** A busy machine lowers the turbo frequency of the tested
  core, and the faults of a degraded core show up at the highest frequency. The test is
  still valid on a busy machine, but it is less sensitive. The load average at the start is
  printed in the report.
- **Give it time.** The faults are rare events. On the investigated host the worst core
  produced a visible fault once in 15-30 minutes under the service, the second one about ten
  times less often. Ten minutes are a quick look; an hour or more per suspected CPU is what
  a ticket needs.

Ctrl-C stops the test and still prints the report of what was done.

Exit status: `0` every tested CPU passed, `1` at least one CPU failed, `2` the test couldn't
be run or was interrupted.

## The report

The report is printed and saved to a file. It has the CPU model, the microcode, the kernel,
the command line, a table with one row per CPU, and every wrong result with its time.

`--self-test` runs the tool for a few seconds on four *fake* CPUs, into which the tool
itself injects wrong results and crashes. It shows what a failure looks like and that
failures are counted. This is its output, **not a result of a real machine**:

```text
 CPU  core type  time, s   MHz max/avg     units data errors  crashes  result
   0     -    -        6             -       539           0        0  PASS
   1     -    -        6             -       517           7        0  FAIL
   2     -    -        6             -       364           0        4  FAIL
   3     -    -        6             -       364           0        4  FAIL

Wrong results by workload (errors / units):
  CPU   0: hash 0/90, json 0/90, lz4 0/90, memory 0/90, ordered-map 0/89, zstd 0/90
  CPU   1: hash 4/86, json 0/86, lz4 1/88, memory 0/88, ordered-map 1/82, zstd 1/87
  ...

CPU 1 (core -, threads of the core: -), time is the test time of this CPU:
  [     0.2 s] hash (unit 2, pass 0): the digest of the results is 6590db6a61574ead, the reference CPUs computed 6590db6a61574eac
  [     0.9 s] zstd (unit 4, pass 1): the digest of the results is c2fface6db7a1616, the reference CPUs computed c2fface6db7a1617
  ...

CPU 2 (core -, threads of the core: -), time is the test time of this CPU:
  [     1.5 s] the worker was killed by SIGSEGV (invalid memory access)
  ...
```

On a real machine the columns `core`, `type` (`P` or `E` on a hybrid processor) and `MHz`
are filled from `/sys`.

How to read a real report:

- **Some CPUs fail and the control CPUs pass**: these CPUs are faulty. Software can't make
  the same binary with the same data fail on one CPU only.
- **Every CPU passes**: nothing was found in this time. It doesn't prove that the CPUs are
  healthy: run longer, with less other load.
- **Every CPU fails, the control ones too**: the fault isn't tied to a core. Suspect the
  memory, the power supply, the cooling or the tool itself, and check with the tools below.
- **The reference CPUs disagree** (the tool stops with this message): one of the reference
  CPUs is faulty itself. Choose others with `--reference-cpus`.

A wrong result is described as precisely as it is known, for example which byte of which
buffer differs and by how many bits, or the error of the decoder or of the JSON parser.

## Cross-check with independent tools

A report of a tool written for the occasion is easier to accept together with the result of
a well-known one. Bind a known stress test to the same single CPU and compare a suspected
CPU with a control one. The commands below were **not** run while this README was written:
check the options against the version you get.

**stress-ng** (packaged for Alpine):

```sh
apk add stress-ng
for cpu in 8 10 0 16; do
  echo "=== CPU $cpu"
  stress-ng --taskset "$cpu" --cpu 1 --cpu-method all --verify --timeout 30m --metrics-brief
done
```

`--verify` makes it check its own results; a failure is printed as an error of a method.

**mprime** (Prime95 for Linux, <https://www.mersenne.org/download/>). The binary needs
glibc, so on Alpine run it in a Debian container which is restricted to the CPU:

```sh
# put the unpacked mprime into ./mprime first
docker run --rm -it --cpuset-cpus 8 -v "$PWD/mprime":/mprime -w /mprime debian:bookworm-slim \
  ./mprime -t
```

`-t` starts the torture test. A hardware fault is reported in the output and in
`results.txt` as `FATAL ERROR` or `Hardware failure detected`. Repeat with
`--cpuset-cpus 0` for the control.

**y-cruncher** (<http://www.numberworld.org/y-cruncher/>) has a static Linux build and a
stress tester in its menu. Start it bound to the CPU, `taskset -c 8 ./y-cruncher`, and
choose the stress tester.

Whatever the tool, the argument for the provider is the same: the same test passes on the
control CPUs and fails on the suspected ones.

## Limits

- A pass isn't a proof of health, see above.
- The tool can't make the other processes of the machine idle. It only starts nothing else
  itself.
- The numbers of data errors of different CPUs are comparable only for equal test times.
- A fault of the memory looks like wrong results too, but it doesn't follow a CPU.
- The frequency is read from `cpufreq` twice a second: it is an estimate.

## Development

```sh
cargo test --release      # the workloads, the detection of damaged data
cargo run --release -- --self-test
cargo run --release -- --no-pin --cpus 0,1 --seconds 5   # on a system without sched_setaffinity
```

`--no-pin` doesn't bind the workers to CPUs. It is only for trying the tool on a system
where binding isn't available: its result says nothing about particular CPUs.

The environment variable `CORECHECK_INJECT` (`corrupt`, `segv`, `ill`) makes the workers
misbehave on purpose. `--self-test` uses it.
