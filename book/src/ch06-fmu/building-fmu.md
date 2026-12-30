# Building a Test FMU

Let's build a complete test FMU from scratch. This hands-on exercise demonstrates how external models integrate with r-sim.

## Creating the FMU Crate

r-sim includes a `fmu_test` crate that serves as a minimal FMU:

```rust
// fmu_test/src/lib.rs

#[no_mangle]
pub extern "C" fn do_step(time: f64) -> f64 {
    // Simple model: output increases linearly with time
    time + 1.0
}
```

The `Cargo.toml` must specify `cdylib` to produce a C-compatible dynamic library:

```toml
# fmu_test/Cargo.toml
[package]
name = "fmu_test"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]
```

## Building It

```bash
cargo build
```

The library is produced at `target/debug/deps/libfmu_test.dylib`.

## Using It

```toml
# fmu_config.toml
[[tasks]]
type = "Fmu"
name = "TestModel"
path = "./target/debug/deps/libfmu_test.dylib"
```

```bash
./target/debug/r-sim run -c fmu_config.toml -s 3 -t 500
```

You'll see:

```
Library loaded successfully for task: TestModel
Executing FMU Task TestModel at time 0.5s
  FMU result: 1.5
```

## A More Realistic Example

Let's create a temperature dynamics model:

```rust
// A simple thermal model: dT/dt = (T_ambient - T) / tau + Q / C
// Using Euler integration: T[n+1] = T[n] + dt * dT/dt

static mut TEMPERATURE: f64 = 20.0; // Initial temperature (°C)

#[no_mangle]
pub extern "C" fn do_step(time: f64) -> f64 {
    let dt = 0.5;        // Time step (must match r-sim config)
    let t_ambient = 20.0; // Ambient temperature
    let tau = 10.0;       // Thermal time constant (seconds)
    let q_dot = 50.0;     // Heat input (Watts)
    let c = 100.0;        // Thermal capacity (J/°C)
    
    unsafe {
        let dt_dt = (t_ambient - TEMPERATURE) / tau + q_dot / c;
        TEMPERATURE += dt * dt_dt;
        TEMPERATURE
    }
}
```

This model shows a temperature rising from 20°C toward an equilibrium point, with the rate governed by the thermal time constant.

> **Warning:** Using `static mut` for state in C-exported functions is `unsafe` and not thread-safe. In production, you would use a proper state management approach (e.g., passing a context pointer). This example prioritizes clarity over safety for educational purposes.

> **Exercise:** Modify the thermal model to accept the heat input as a parameter (via the `gain` parameter). Using the web API, change the heat input at runtime and observe how the temperature response changes.

## A model with several signals

`do_step(time) -> f64` gives one output and takes no input, which is enough for an exercise and not enough for a plant: a plant has several states, and a link carries all of them in one frame. A model may export the named-signal ABI instead, and the framework prefers it when it is present:

```rust
#[no_mangle] pub extern "C" fn fmu_inputs(buffer: *mut u8, length: usize) -> usize;
#[no_mangle] pub extern "C" fn fmu_outputs(buffer: *mut u8, length: usize) -> usize;
#[no_mangle] pub extern "C" fn fmu_set_input(name: *const c_char, value: f64);
#[no_mangle] pub extern "C" fn fmu_get_output(name: *const c_char) -> f64;
#[no_mangle] pub extern "C" fn fmu_step(step_seconds: f64);
```

- `fmu_inputs` and `fmu_outputs` write the names, one per line, into the buffer that the caller gives. A call with a null buffer gives the length that the list needs, so a model never has to allocate for the caller.
- `fmu_set_input` receives every input before the step. A name that the model does not know is ignored, so a dependency may hand a model a signal that it has no use for.
- `fmu_step` advances the model by the step of the loop, not to an absolute time: the state lives inside the library.
- `fmu_get_output` answers for every name that the model listed. A name that the model does not know gives `NaN`.

A model that lists its outputs without `fmu_get_output` is a model that cannot be read, and the framework refuses it at load time instead of reading zeros for a whole run.

The demonstration of this book — an altitude-hold loop over a real-time link — is built from one such model and a stand-in for the target. See the `avio-hil` project for the model, the frame and the bench.
