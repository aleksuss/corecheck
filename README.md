# corecheck

A per-core CPU correctness check. It answers one question: **does a particular CPU of this
machine compute wrong results while the other CPUs compute right ones?**

It was written for a host with a 13th Gen Intel Core i9-13900, where a service crashed and
decoded corrupted data only while it ran on two particular cores. The tool repeats what the
service was doing when it failed, on chosen CPUs, and verifies every result.

> **A PASS in one mode doesn't mean that the core is healthy.** A degraded core may fail only
> at particular frequencies, voltages and temperatures. The first version of this tool held
> one core at its highest turbo frequency for an hour and found nothing on cores which kept
> failing under the service. Use the modes below to change the conditions, and read a PASS
> as "no fault was seen under these conditions".

## How it works

- The tool tests the CPUs in **turns**. By default a turn is one CPU, and nothing else is
  started by the tool.
- For every tested CPU a **child process** is started and bound to that CPU with
  `sched_setaffinity(2)`. The child checks with `sched_getcpu(3)` that it runs there.
- The child repeats verified workloads for the time of the turn:

  | workload | what is executed | what is verified |
  |---|---|---|
  | `memory` | copies of a 32 MiB buffer with AVX2 loads and stores, with `rep movsb` and with the `memcpy` of libc; compares with AVX2 `vpcmpeqb`/`vpmovmskb` and with `memcmp`; short copies of 64 KiB-1 MiB | the copy equals the source; a single flipped bit is found at exactly its offset |
  | `lz4` | compression and decompression of LZ4 frames (liblz4 1.10, linked blocks, content checksum) | the checksum of the frame, the decompressed bytes, the compressed bytes |
  | `zstd` | compression and decompression with zstd 1.6 (level 3, checksum) | the same |
  | `json` | parsing of JSON documents of 8 KB-2.9 MB and writing them back (`serde_json`) | the document is parsed, the bytes written back equal the document |
  | `hash` | SHA-256 and SHA3-256 of 1 KiB-4 MiB | two runs give the same hash; the implementations are checked against FIPS test vectors |
  | `ordered-map` | inserts, lookups and removals in an ordered map with 32-byte keys | every key is found, the order of the keys |
  | `memtable` (optional) | RocksDB 10.4: batches of `put`, reads from the memtable and from flushed zstd files, a batched read, an iterator, a compaction | every value read back, the order and the number of the keys, the errors of RocksDB |

- Every result is also compared with a **reference**: digests of the same computations made
  on the reference CPUs before the test. By default two reference CPUs are used, a P-core
  and an E-core, and they have to agree with each other.
- A child **killed by a signal** (`SIGSEGV`, `SIGILL`, `SIGBUS`, ...) is counted as a failure
  of the CPU it was bound to, and a new child continues the test of that CPU. What the child
  had reported before it died is kept.
- The program and the input data are identical for every CPU. The only thing that differs
  between the rows of the report is the CPU.

## Modes

The modes change the conditions of a turn. They can be combined in any way.

| option | what it changes | why |
|---|---|---|
| *(none)* | the tested CPU works without pauses, alone | the highest turbo frequency of one core |
| `--bursty` | the work comes in random bursts of 0.5-50 ms with sleeps of 1-100 ms | the core keeps leaving its idle states and changing frequency and voltage, as under a service; the tested CPU is busy for about a third of the time |
| `--smt` | all threads of a core are tested at the same time, e.g. CPU 8 together with 9 | both threads of the core are loaded, as under a service; every thread is verified and has its own row |
| `--background LIST` | these CPUs are loaded during every turn, except the tested ones; `all` for every CPU | lower frequencies and a higher temperature of the package, as under a loaded machine |
| `--background-duty N` | how busy the background CPUs are, in percent (default 50) | |
| `--memtable DIR` | adds the `memtable` workload; `DIR` is for the databases | the code path most of the crashes of the service were on |

Notes:

- The background workers run the same verified workloads, so a wrong result of a background
  CPU is reported too, in a table of its own. With `--background all` the suspected CPUs
  are the background of the control ones and the other way round.
- `--background` loads the machine for the whole test. On a machine with other services
  choose a time when that is acceptable, or limit the list and the duty, for example
  `--background 0-15 --background-duty 30`.
- A worker uses about 150 MiB of memory. `--background all` on 32 CPUs needs about 5 GiB.
- With `--memtable` every tested CPU and every reference CPU has a database of a few MiB in
  `DIR`. Use a tmpfs such as `/dev/shm/corecheck`, so the disk isn't a part of the test. The
  flush and compaction threads of RocksDB run on the tested CPU as well. The background
  workers don't run RocksDB.

## Build

The default build is one static binary (musl), which runs on Alpine and on any other x86-64
Linux. One command, with Docker, from the directory of this README:

```sh
docker run --rm -v "$PWD":/src -w /src rust:alpine \
  sh -c 'apk add --no-cache build-base >/dev/null && cargo build --release --locked'
```

The binary is `target/release/corecheck`. `build-base` gives the C compiler for liblz4 and
zstd, whose sources come with the crates.

### With RocksDB (`--memtable`)

RocksDB needs a C++ compiler and libclang at build time, and on Alpine the binary can't be
fully static then. **This build wasn't tried on Alpine while the tool was written**; if it
fails, the default build has all the other modes.

```sh
docker run --rm -v "$PWD":/src -w /src rust:alpine sh -c '
  apk add --no-cache build-base clang-dev llvm-dev linux-headers >/dev/null &&
  RUSTFLAGS="-C target-feature=-crt-static" cargo build --release --locked --features rocksdb'
```

The binary needs the C++ runtime on the host: `apk add libstdc++ libgcc`.

## Run

Run the binary on the host itself, not in a container with a restricted CPU set, as a user
who may use every CPU (root is the simplest).

```sh
# a first look that everything works: two control CPUs, 30 seconds each
./target/release/corecheck --cpus 0,16 --seconds 30

# the long run: the cores of CPU 8, 10 and 4 (control), both threads of a core together,
# bursty work, the rest of the machine loaded for half of the time; 3 cores x 1 h x 4 rounds
./target/release/corecheck --cpus 8,10,4 --smt --bursty \
    --background all --background-duty 50 --seconds 3600 --rounds 4

# the same with RocksDB, for a binary built with it
./target/release/corecheck --cpus 8,10,4 --smt --bursty \
    --background all --background-duty 50 --seconds 3600 --rounds 4 \
    --memtable /dev/shm/corecheck
```

If the long run finds nothing, change the conditions rather than repeat it: without
`--background`, without `--bursty`, with another `--background-duty`.

| option | meaning | default |
|---|---|---|
| `--cpus LIST` | CPUs to test, in this order; `8,10,0-3` or `all` | `8,9,10,11,0,2,4,12,16` |
| `--reference-cpus LIST` | one or two CPUs which compute the reference | `0,16` |
| `--seconds N` | time of a turn | `600` |
| `--rounds N` | how many times the list of CPUs is repeated | `1` |
| `--seed N` | seed of the test data | `0x5eedc0de` |
| `--report PATH` | file for the report | `corecheck-report-<UTC time>.txt` |
| `--self-test` | shows how failures are reported, see below | |

Before the run:

- **All used CPUs have to be online.** A CPU which was taken offline is reported as
  `SKIPPED` with the command which brings it back
  (`echo 1 > /sys/devices/system/cpu/cpuN/online`).
- **Give it time.** The faults are rare events. On the investigated host the worst core
  produced a visible fault once in 15-30 minutes under the service, the second one about ten
  times less often.

Ctrl-C stops the test and still prints the report of what was done.

Exit status: `0` every CPU passed, `1` at least one CPU failed (a background one counts),
`2` the test couldn't be run or was interrupted.

## The report

The report is printed and saved to a file. It has the CPU model, the microcode, the kernel,
the command line, the conditions of the test, a table with one row per CPU, and every wrong
result with its time. The columns `busy %`, `MHz max/avg` and `max °C` show the conditions
the CPU really worked under: the share of the time it was busy, its frequency after a unit
of work, and the highest temperature of the processor package.

`--self-test` runs the tool for a few seconds on four *fake* CPUs, into which the tool
itself injects wrong results and crashes. It shows what a failure looks like and that
failures are counted. This is its output, **not a result of a real machine**:

```text
Tested CPUs:
 CPU  core type  time, s busy %  MHz max/avg  max °C     units data errors  crashes  result
   0     -    -        6     99            -       -       943           0        0  PASS
   1     -    -        6     92            -       -       871          13        0  FAIL
   2     -    -        6     66            -       -       556           0        4  FAIL
   3     -    -        6     66            -       -       556           0        4  FAIL

Wrong results by workload (errors / units):
  CPU 0                : hash 0/157, json 0/157, lz4 0/157, memory 0/158, ordered-map 0/157, zstd 0/157
  CPU 1                : hash 2/145, json 1/145, lz4 4/145, memory 3/146, ordered-map 2/145, zstd 1/145
  ...

CPU 1 (core -, threads of the core: -), time is the test time of this CPU:
  [     0.1 s] hash (unit 2, pass 0): the digest of the results is 6590db6a61574ead, the reference CPUs computed 6590db6a61574eac
  [     0.5 s] lz4 (unit 12, pass 0): the digest of the results is d4b4420ac45eb682, the reference CPUs computed d4b4420ac45eb683
  ...

CPU 2 (core -, threads of the core: -), time is the test time of this CPU:
  [     1.5 s] the worker was killed by SIGSEGV (invalid memory access)
  ...
```

On a real machine the columns `core`, `type` (`P` or `E` on a hybrid processor), `MHz` and
`°C` are filled from `/sys`.

How to read a real report:

- **Some CPUs fail and the control CPUs pass**: these CPUs are faulty. Software can't make
  the same binary with the same data fail on one CPU only.
- **Every CPU passes**: no fault was seen under these conditions. It doesn't prove that the
  CPUs are healthy: change the mode, run longer.
- **Every CPU fails, the control ones too**: the fault isn't tied to a core. Suspect the
  memory, the power supply, the cooling or the tool itself, and check with the tools below.
- **The reference CPUs disagree** (the tool stops with this message): one of the reference
  CPUs is faulty itself. Choose others with `--reference-cpus`.

A wrong result is described as precisely as it is known, for example which byte of which
buffer differs and by how many bits, or the error of the decoder, of the JSON parser or of
RocksDB.

## Cross-check with independent tools

A report of a tool written for the occasion is easier to accept together with the result of
a well-known one. Bind a known stress test to the same CPUs and compare the suspected ones
with the control ones. The commands below were **not** run while this README was written:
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
glibc, so on Alpine run it in a Debian container which is restricted to the CPUs:

```sh
# put the unpacked mprime into ./mprime first
docker run --rm -it --cpuset-cpus 8,9 -v "$PWD/mprime":/mprime -w /mprime debian:bookworm-slim \
  ./mprime -t
```

`-t` starts the torture test. A hardware fault is reported in the output and in
`results.txt` as `FATAL ERROR` or `Hardware failure detected`. Repeat with
`--cpuset-cpus 4,5` for the control.

**y-cruncher** (<http://www.numberworld.org/y-cruncher/>) has a static Linux build and a
stress tester in its menu. Start it bound to the CPUs, `taskset -c 8,9 ./y-cruncher`, and
choose the stress tester.

**The service itself** is the strongest test, because it is the load the cores failed
under: a second instance with an empty database, restricted to the suspected core
(`docker run --cpuset-cpus 8,9 ...`), and then the same instance on a control core.

Whatever the tool, the argument for the provider is the same: the same test passes on the
control CPUs and fails on the suspected ones.

## Limits

- A PASS isn't a proof of health, in any mode.
- The tool can't make the other processes of the machine idle, and it doesn't control the
  frequency, the voltage or the temperature. It only creates load and reports what it sees.
- The numbers of data errors of different CPUs are comparable only for equal test times and
  the same mode.
- A fault of the memory looks like wrong results too, but it doesn't follow a CPU.
- The frequency and the temperature are read from `/sys` twice a second, after a unit of
  work: they are estimates.

## Development

```sh
cargo test --release                       # the workloads, the pace, the detection of damaged data
cargo test --release --features rocksdb    # the same with the RocksDB workload
cargo run --release -- --self-test
cargo run --release -- --no-pin --cpus 0,1 --bursty --background 2,3 --seconds 5
```

`--no-pin` doesn't bind the workers to CPUs. It is only for trying the tool on a system
where binding isn't available: its result says nothing about particular CPUs.

The environment variable `CORECHECK_INJECT` (`corrupt`, `segv`, `ill`) makes the workers
misbehave on purpose. `--self-test` uses it.
