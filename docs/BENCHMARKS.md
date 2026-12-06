# Benchmarks: Rust version vs. Python version

The commander started as a Python project,
[factorio-ai-commander](https://github.com/saudademjj/factorio-ai-commander). The Rust version keeps the same tools and
the same planning algorithms, so the two can be given the same input and compared. This page lists what we measured,
how, and what we did not measure.

## Planner computation

Planning is real computation: a linear program for the recipe ratios, and A* searches that lay belts tile
by tile around what is already built. We timed both inside one process, so RCON, the MCP transport and start-up are
not counted.

| Case | Python version | Rust version | Speed-up |
|---|---|---|---|
| **Ratio solving** (`solve`) | | | |
| Iron gear wheels, 2/s | 4.18 ms | 0.84 ms | 5.0× |
| Electronic circuits, 15/s | 4.32 ms | 0.87 ms | 5.0× |
| Processing units, 1/s, productivity modules and 8 beacons | 5.31 ms | 1.18 ms | 4.5× |
| Utility science packs, 1/s | 5.32 ms | 1.26 ms | 4.2× |
| Low density structures, 2/s | 4.75 ms | 1.08 ms | 4.4× |
| All five | 23.9 ms | 5.2 ms | **4.6×** |
| **Belt routing** (`Router.route`) | | | |
| Field 1: 843 obstacles; route of 147 belts and 5 underground pairs | 156 ms | 3.9 ms | 40× |
| Field 2: 827 obstacles; 170 belts, 4 pairs | 218 ms | 9.9 ms | 22× |
| Field 3: 841 obstacles; 169 belts, 6 pairs | 281 ms | 11.8 ms | 24× |
| Field 4: 851 obstacles; 164 belts, 4 pairs | 204 ms | 6.6 ms | 31× |
| Field 5: 846 obstacles; 135 belts, 6 pairs | 122 ms | 2.1 ms | 59× |
| All five | 982 ms | 34 ms | **29×** |

**The results are identical.** Both programs write every result to JSON. The five ratio results match field for field,
and the five routes match tile for tile.

**Why the two gaps differ.** Both versions hand the linear program to the same solver, HiGHS: the Python version
through SciPy's `linprog`, the Rust version linked directly. The Rust version prefers COPT 8 when it is installed and
licensed; it was not installed on the test machine. So the ratio numbers measure the work around the linear program:
walking the recipe graph, building the matrix, choosing machines and modules, and assembling the result. Belt routing
is all project code, A* with the game's underground-belt pairing rules, and that is where Rust gains the most.

### How it was measured

- Each case runs once to warm up, then repeats for at least 1 s and at least 5 calls. The program reports the median
  call.
- Each program ran 3 times, alternating between versions. The table shows the median of the 3 runs.
- Python varied by at most 3% between runs. Rust varied by at most 4%, except fields 3 and 4: one run took 9.4 ms
  instead of about 11.8 ms, and 4.2 ms instead of 6.6 ms.
- The ratio cases use the products and rates of the start-up benchmark below. The processing-unit case may use
  productivity module 3 and speed module 3.
- Each route field is 160 × 96 tiles:
  - three south-running belt walls at x = 40, 80 and 120, which the route has to tunnel under;
  - then 700 attempts to place an assembling machine 1, a stone furnace or a wooden chest at a pseudo-random spot,
    skipping any that overlap.
- The route is a transport belt from the middle of the west edge to a point on the east edge.
- The fields come from a 64-bit linear congruential generator that is written the same way in both programs. That is
  why the obstacle counts and the routes can be compared.
- Measured on 2026-12-06 on the same machine as the start-up benchmark below:
  - Python version at commit `9b87461`, Python 3.12.3 with SciPy 1.18.1, NumPy 2.5.5 and pydantic 2.14.4;
  - Rust version at commit `1ecbf87` plus the benchmark program, built with `--release` on rustc 1.99.1;
  - both use their bundled *Space Age* 2.1 data, which is the same file in both repositories.

The programs are [`bench/planner-bench.py`](../bench/planner-bench.py) and
[`rust/examples/planner_bench.rs`](../rust/examples/planner_bench.rs).

### Reproduce

You need bash, jq, Python 3.11 or newer, and the Rust toolchain with CMake and a C++ compiler. Leave `COPT_HOME`
unset so that both versions use HiGHS.

```bash
git clone https://github.com/saudademjj/factorio-ai-commander.git py
python3 -m venv py/.venv && py/.venv/bin/pip install ./py

git clone https://github.com/saudademjj/factorio-ai-commander-space-age.git rs
(cd rs/rust && cargo build --release --locked --example planner_bench)

for r in 1 2 3; do
  PYTHONPATH=py py/.venv/bin/python rs/bench/planner-bench.py out
  rs/rust/target/release/examples/planner_bench out
done
diff <(jq -S . out/python.json) <(jq -S . out/rust.json) && echo identical
```

Each line of output is `label kind case median_us runs`.

## Start-up, memory and install size

### Results

| | Python version | Rust version | Change |
|---|---|---|---|
| MCP server start until the tool list is ready | 854 ms | 157 ms | 5.4× faster |
| Peak memory after one planning call | 143.6 MB | 20.2 MB | 86% less |
| What you install | Python 3.11+ and 31 packages (219 MB of `site-packages`) | one executable: 18 MB stripped, 99 MB as built | no runtime needed |
| Tools | 14 | the same 14, plus `satisfy_research_trigger` | |
| `calc_ratio` results on the 5 test cases | | identical | |

Times and memory are medians of 10 fresh processes per version, run alternately. The spread was small: start-up took
849-887 ms for Python and 155-158 ms for Rust, and peak memory was 143.3-143.9 MB and 19.8-20.8 MB.

The Rust release profile keeps line-level debug information so that crash reports have useful backtraces. On Linux
that information is stored inside the executable, which is why the file is 99 MB before `strip`.

### Setup

- Measured on 2026-12-05 on a Linux x86_64 virtual machine: AMD EPYC 7R13, 4 vCPU, 15 GB RAM, Ubuntu 24.04.
- Python version at commit `3ff61f3`, Python 3.12.3 with mcp 2.3.0, pydantic 2.14.4, numpy 2.5.5 and scipy 1.18.1.
- Rust version at commit `07de7d0`, built with `cargo build --release --locked` on rustc 1.99.1.
- No game was running. Both versions noticed this and used their bundled game data.

Each run starts a new server process, completes the MCP handshake, lists the tools, makes one `calc_ratio` call and
reads the peak resident memory (`VmHWM`) of the process. The call cycles through five cases: iron gear wheels,
electronic circuits, processing units with productivity modules and beacons, utility science packs, and low density
structures. The script is [`bench/mcp-bench.sh`](../bench/mcp-bench.sh).

### Reproduce

You need Linux, bash 5, jq, Python 3.11 or newer, and the Rust toolchain with CMake and a C++ compiler.

```bash
git clone https://github.com/saudademjj/factorio-ai-commander.git py
python3 -m venv py/.venv && py/.venv/bin/pip install ./py

git clone https://github.com/saudademjj/factorio-ai-commander-space-age.git rs
(cd rs/rust && cargo build --release --locked --bin fai-mcp)

for r in $(seq 0 9); do
  rs/bench/mcp-bench.sh python $((r % 5)) out -- py/.venv/bin/fai-mcp
  rs/bench/mcp-bench.sh rust   $((r % 5)) out -- rs/rust/target/release/fai-mcp
done
```

Each line of output is `label case ready_ms first_call_ms peak_rss_mb tools`. Compare results with
`diff <(jq -S 'del(.warn)' out/python.0.json) <(jq -S 'del(.warn)' out/rust.0.json)`. The `warn` field is left out
because it quotes the operating system's connection error, which the two languages word differently.
`first_call_ms` is printed for completeness, but without a game it mostly measures the reconnect policy, as
explained below.

## What we did not measure

- **In-game response time.** When you type `@ai ...`, most of the waiting is the language model and the game
  itself. The planner's computation and local start-up are only part of that, so these numbers do not mean that the
  AI answers 29× faster.
- **Repeated tool calls without a game.** When no game is connected, both versions try to reconnect before every
  call and wait between attempts (0.5 s, doubling up to 10 s). That waiting would dominate any comparison, so we did
  not report call latency. The planner benchmark above calls the planner directly instead.
- **Planning against a live game.** That needs a running Factorio server and a fixed save, which this setup does not
  have yet.
- **Layout templates.** The Rust version reorganized the templates that lay out whole production blocks, so they no
  longer produce the same blocks as the Python version. We only compare code that gives identical results.
