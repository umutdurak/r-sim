# r-sim: Real-Time Co-Simulation Framework

A modular, real-time co-simulation framework written in Rust for hardware-in-the-loop (HIL) and software-in-the-loop (SIL) testing. r-sim provides deterministic task scheduling, FMU integration, multi-protocol I/O support, and a web-based monitoring interface.

> **Developed with [Antigravity](https://deepmind.google/) and [Opus](https://www.anthropic.com/)** — AI-assisted pair programming tools by Google DeepMind and Anthropic.

## Features

- **Task-based simulation engine** — Periodic execution with configurable time steps and topological dependency ordering
- **FMU co-simulation** — Load and execute external models via dynamic libraries (`cdylib`), with
  either a single `do_step` output or a set of named inputs and outputs
- **Data flow between tasks** — Outputs move to the inputs of the tasks that depend on them, by name,
  directly or through a memory block that models a one-cycle delay
- **Framed serial link** — One frame per step over a serial port, with a sequence counter and a CRC,
  fault counters, and a pseudo-terminal fallback for a bench without hardware
- **UDP, GPIO, Analog, Modbus TCP** — The remaining I/O tasks; only UDP and Serial drive a device
- **Causal loop detection** — Automatic cycle detection with memory block resolution
- **Timing record** — Lateness, deadline misses, busy time and a histogram of every cycle, at the end
  of a run and through the web interface
- **Real-time service** — `--rt` locks the memory of the process and asks for `SCHED_FIFO`
- **Web monitoring** — Real-time `/data`, `/graph`, and `/parameters` endpoints via Warp
- **Lifecycle control** — HTTP-based pause/resume/stop control
- **TOML configuration** — Declarative simulation setup with task definitions, dependencies, and logging
- **Scenario management** — Save, load, and list simulation configurations
- **CSV data logging** — Configurable output logging with selectable signals
- **Custom task API** — Extensible `SimulationTask` trait for user-defined components via `TaskFactory`

## Quick Start

```bash
# Build the framework and test FMU
cargo build

# Run with default config
./target/debug/r-sim run -c default_config.toml -s 10 -t 100

# Run with custom duration and time step
./target/debug/r-sim run -c my_config.toml --simulation-duration-secs 60 --time-step-millis 50

# Run a 100 Hz hardware-in-the-loop loop, silently, with the real-time service of the kernel
./target/debug/r-sim run -c my_config.toml -s 60 -t 10 --quiet --rt
```

## CLI Commands

```bash
r-sim run -c <CONFIG> -s <SECS> -t <MS>    # Run simulation
r-sim control start|pause|resume|stop       # Lifecycle control
r-sim scenario save <NAME> -c <CONFIG>      # Save scenario
r-sim scenario load <NAME> -s <SECS> -t <MS> # Load and run scenario
r-sim scenario list                         # List saved scenarios
```

## Configuration Example

```toml
time_multiplier = 1.0

[[tasks]]
type = "Fmu"
name = "PlantModel"
path = "./target/debug/deps/libfmu_test.dylib"

[[tasks]]
type = "Custom"
name = "Controller"

[[tasks]]
type = "Gpio"
name = "SensorInput"
pins = [1, 2, 3]

[[dependencies]]
from = "SensorInput"
to = "Controller"
type = "direct"
data_flow = "output_to_input"

[[dependencies]]
from = "Controller"
to = "PlantModel"
type = "direct"
data_flow = "output_to_input"

[logging]
log_file = "simulation_log.csv"
log_interval_millis = 100
logged_outputs = { Controller = ["custom_output"] }
```

## Web API

While running, the framework exposes endpoints on `http://127.0.0.1:3030`:

| Endpoint | Method | Description |
|---|---|---|
| `/data` | GET | Simulation time, task execution times |
| `/graph` | GET | Task graph with dependencies |
| `/parameters` | GET | All task parameters |
| `/parameters/set` | POST | Update a task parameter at runtime |
| `/control?cmd=pause\|resume\|stop` | GET | Lifecycle control |

## Testing

```bash
# Run all 26 integration tests
cargo test --test integration_test -- --test-threads=1
```

See [test_plan.sdoc](test_plan.sdoc) for the full test plan covering 29 test cases across core simulation, FMU, I/O, configuration, robustness, and advanced features.

## Project Structure

```
r-sim/
├── src/main.rs              # CLI entry point
├── framework/src/lib.rs     # Core simulation engine
├── fmu_test/src/lib.rs      # Test FMU (cdylib)
├── tests/
│   ├── integration_test.rs  # 26 Rust integration tests
│   └── run_tests.sh         # Shell-based test runner
├── default_config.toml      # Example configuration
└── test_plan.sdoc           # Requirements-traced test plan
```

## License

See [LICENSE](LICENSE) for details.
