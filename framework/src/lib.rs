use async_trait::async_trait;
use csv::Writer;
use libloading::{Library, Symbol};
use petgraph::algo::toposort;
use petgraph::graph::{DiGraph, NodeIndex};
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use thiserror::Error;
use tokio::fs;
use tokio::sync::{watch, RwLock};
use tokio::time::{self, Duration};
use warp::Filter;

mod frame;
pub use frame::{crc16, frame_len, Decoder, Frame, LinkCounters, KIND_STATE, MAX_SIGNALS};

/// Silences the per-step log of the simulation loop (REQ-QUIET-LOOP).
///
/// A cycle at 100 Hz or faster cannot print ten lines per step: the standard output becomes the
/// slowest part of the cycle, and the log itself causes the deadline misses that the loop measures.
static QUIET: AtomicBool = AtomicBool::new(false);

/// Sets whether the simulation loop logs each step.
pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

/// Tells whether the simulation loop is silent.
pub fn is_quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

/// Prints one line unless the loop runs quiet.
macro_rules! logln {
    ($($arg:tt)*) => {
        if !$crate::is_quiet() {
            println!($($arg)*);
        }
    };
}

#[derive(Error, Debug)]
pub enum FrameworkError {
    #[error("Configuration error: {0}")]
    ConfigurationError(String),
    #[error("Graph error: {0}")]
    GraphError(String),
    #[error("I/O error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("CSV error: {0}")]
    CsvError(#[from] csv::Error),
    #[error("TOML deserialization error: {0}")]
    TomlError(#[from] toml::de::Error),
    #[error("Task execution error: {0}")]
    TaskExecutionError(String),
    #[error("Web server error: {0}")]
    WebServerError(String),
    #[error("Libloading error: {0}")]
    LibloadingError(String),
    #[error("Unknown error: {0}")]
    Unknown(String),
}

/// Represents the current status of the simulation.
#[derive(Debug, Clone, PartialEq)]
pub enum SimulationStatus {
    Stopped,
    Running,
    Paused,
}

/// Represents the data to be monitored in real-time.
#[derive(Debug, Clone, Serialize)]
pub struct SimulationData {
    pub current_time_secs: f64,
    pub task_outputs: HashMap<String, HashMap<String, f64>>,
    pub task_execution_times_micros: HashMap<String, u64>,
    /// The timing record of the loop (REQ-TIMING-ACCOUNTING).
    pub timing: TimingStats,
}

/// Records how well the loop of the simulation kept its schedule (REQ-TIMING-ACCOUNTING).
///
/// A cycle that runs late does not fail in an obvious way: it stays silent and the plant drifts.
/// The record makes lateness, deadline misses and the busy part of each cycle visible, so a run on
/// a laptop and a run on a Raspberry Pi compare with figures rather than impressions.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TimingStats {
    /// The number of cycles the loop ran.
    pub ticks: u64,
    /// The number of cycles that ended later than their deadline.
    pub missed: u64,
    /// The worst lateness of the start of a cycle, in microseconds.
    pub max_late_us: u64,
    /// The mean lateness of the start of a cycle, in microseconds.
    pub mean_late_us: f64,
    /// The worst busy time of a cycle, from its start to its last write, in microseconds.
    pub max_busy_us: u64,
    /// The mean busy time of a cycle, in microseconds.
    pub mean_busy_us: f64,
    /// The number of cycles whose lateness stayed under 100 µs.
    pub late_under_100us: u64,
    /// The number of cycles whose lateness stayed between 100 µs and 1 ms.
    pub late_under_1ms: u64,
    /// The number of cycles whose lateness was at least 1 ms.
    pub late_over_1ms: u64,
    /// The step of the loop, in microseconds.
    pub step_us: u64,
}

impl TimingStats {
    /// Adds one cycle to the record.
    fn record(&mut self, late: Duration, busy: Duration, step: Duration) {
        self.ticks += 1;
        self.step_us = step.as_micros() as u64;
        let late_us = late.as_micros() as u64;
        self.max_late_us = self.max_late_us.max(late_us);
        self.mean_late_us += (late_us as f64 - self.mean_late_us) / self.ticks as f64;
        if late >= step {
            self.missed += 1;
        }
        if late_us < 100 {
            self.late_under_100us += 1;
        } else if late_us < 1_000 {
            self.late_under_1ms += 1;
        } else {
            self.late_over_1ms += 1;
        }
        let busy_us = busy.as_micros() as u64;
        self.max_busy_us = self.max_busy_us.max(busy_us);
        self.mean_busy_us += (busy_us as f64 - self.mean_busy_us) / self.ticks as f64;
    }

    /// Gives the record as one line, for the end of a run.
    pub fn report(&self) -> String {
        if self.ticks == 0 {
            return "no cycles ran".to_string();
        }
        format!(
            "{} cycles of {} µs, {} missed; lateness mean {:.0} µs, worst {} µs; busy mean {:.0} µs, worst {} µs; <100 µs {}, <1 ms {}, >=1 ms {}",
            self.ticks,
            self.step_us,
            self.missed,
            self.mean_late_us,
            self.max_late_us,
            self.mean_busy_us,
            self.max_busy_us,
            self.late_under_100us,
            self.late_under_1ms,
            self.late_over_1ms
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WebTaskInfo {
    pub name: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebDependencyInfo {
    pub from_task: String,
    pub to_task: String,
    pub data_flow: String,
    pub dep_type: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebGraphInfo {
    pub tasks: Vec<WebTaskInfo>,
    pub dependencies: Vec<WebDependencyInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Parameter {
    Float(f64),
    Integer(i64),
    Boolean(bool),
    String(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetParameterRequest {
    pub task_name: String,
    pub param_name: String,
    pub param_value: Parameter,
}

/// Defines the interface for any simulation task within the framework.
/// Custom components should implement this trait to be integrated into the simulation graph.
#[async_trait]
pub trait SimulationTask: Send + Sync + 'static {
    /// Executes the task for the current simulation time step.
    /// Implementations should perform their core logic here, such as updating internal states,
    /// processing inputs, and producing outputs.
    async fn execute(&mut self, current_time: Duration) -> Result<(), FrameworkError>;
    /// Returns a list of input variable names that this task expects.
    fn get_inputs(&self) -> Vec<String>;
    /// Returns a list of output variable names that this task produces.
    fn get_outputs(&self) -> Vec<String>;
    /// Sets the value of a specific input variable.
    ///
    /// # Arguments
    /// * `name` - The name of the input variable.
    /// * `value` - The value to set for the input variable.
    fn set_input(&mut self, name: &str, value: f64);
    /// Retrieves the current value of a specific output variable.
    ///
    /// # Arguments
    /// * `name` - The name of the output variable.
    ///
    /// # Returns
    /// An `Option<f64>` containing the value if the output variable exists, otherwise `None`.
    fn get_output_value(&self, name: &str) -> Option<f64>;
    /// Retrieves the current value of a specific input variable.
    ///
    /// # Arguments
    /// * `name` - The name of the input variable.
    ///
    /// # Returns
    /// An `Option<f64>` containing the value if the input variable exists, otherwise `None`.
    fn get_input_value(&self, name: &str) -> Option<f64>;
    /// Provides a way to downcast the trait object to a concrete type.
    /// This is useful for accessing specific fields or methods of a concrete task implementation.
    fn as_any(&self) -> &dyn Any;
    /// Provides a mutable way to downcast the trait object to a concrete type.
    /// This is useful for accessing and modifying specific fields or methods of a concrete task implementation.
    fn as_any_mut(&mut self) -> &mut dyn Any;
    /// Returns the name of the task.
    fn get_name(&self) -> String;
    /// Returns a map of parameter names to their current values.
    fn get_parameters(&self) -> HashMap<String, Parameter>;
    /// Sets the value of a specific parameter.
    fn set_parameter(&mut self, name: &str, value: Parameter) -> Result<(), FrameworkError>;
}

// Type alias for a function that creates a Box<dyn SimulationTask> from a TaskConfig
pub type TaskCreator = fn(TaskConfig) -> Result<Box<dyn SimulationTask>, FrameworkError>;

pub struct TaskFactory {
    creators: HashMap<String, TaskCreator>,
}

impl Default for TaskFactory {
    fn default() -> TaskFactory {
        TaskFactory::new()
    }
}

impl TaskFactory {
    pub fn new() -> Self {
        TaskFactory {
            creators: HashMap::new(),
        }
    }

    pub fn register_task(&mut self, task_type: &'static str, creator: TaskCreator) {
        self.creators.insert(task_type.to_string(), creator);
    }

    pub fn create_task(
        &self,
        config: TaskConfig,
    ) -> Result<Box<dyn SimulationTask>, FrameworkError> {
        let task_type_str = match &config {
            TaskConfig::Fmu(_) => "Fmu",
            TaskConfig::Gpio(_) => "Gpio",
            TaskConfig::Serial(_) => "Serial",
            TaskConfig::Udp(_) => "Udp",
            TaskConfig::Analog(_) => "Analog",
            TaskConfig::ModbusTcp(_) => "ModbusTcp",
            TaskConfig::Custom(_) => "Custom",
        };

        if let Some(creator) = self.creators.get(task_type_str) {
            creator(config)
        } else {
            Err(FrameworkError::ConfigurationError(format!(
                "Unknown task type: {}",
                task_type_str
            )))
        }
    }
}

/// The ABI of a model that carries several named signals (REQ-FMU-SIGNALS).
///
/// A model is a dynamic library. It either exports the legacy `do_step(f64) -> f64`, which gives
/// one output for the absolute time of the step, or the named-signal symbols that follow. The
/// framework prefers the named ones, because a plant has several states and a link carries all of
/// them in one frame:
///
/// ```text
/// fmu_inputs(buffer: *mut u8, length: usize) -> usize   the names, one per line
/// fmu_outputs(buffer: *mut u8, length: usize) -> usize  the names, one per line
/// fmu_set_input(name: *const c_char, value: f64)        a name the model does not know is ignored
/// fmu_get_output(name: *const c_char) -> f64            a name the model does not know gives NaN
/// fmu_step(step_seconds: f64)                           advances the model by one step
/// ```
///
/// A call to `fmu_inputs` or `fmu_outputs` with a null buffer gives the length the list needs, so a
/// model never has to allocate for the caller.
pub struct FmuTask {
    name: String,
    inputs: HashMap<String, f64>,
    outputs: HashMap<String, f64>,
    _library: Library, // Store the library to keep it in scope
    do_step_fn: Option<Symbol<'static, unsafe extern "C" fn(f64) -> f64>>,
    step_fn: Option<Symbol<'static, unsafe extern "C" fn(f64)>>,
    set_fn: Option<Symbol<'static, unsafe extern "C" fn(*const std::os::raw::c_char, f64)>>,
    get_fn: Option<Symbol<'static, unsafe extern "C" fn(*const std::os::raw::c_char) -> f64>>,
    last_time: Duration,
    parameters: HashMap<String, Parameter>,
}

/// Reads the names that a model lists through `fmu_inputs` or `fmu_outputs`.
///
/// # Safety
/// The symbol must implement the listing part of the ABI of [`FmuTask`].
unsafe fn fmu_names(
    list: &Symbol<'static, unsafe extern "C" fn(*mut u8, usize) -> usize>,
) -> Vec<String> {
    let length = list(std::ptr::null_mut(), 0);
    if length == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u8; length];
    let written = list(buffer.as_mut_ptr(), buffer.len());
    buffer.truncate(written.min(buffer.len()));
    String::from_utf8_lossy(&buffer)
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

impl FmuTask {
    pub fn new(name: String, path: String) -> Result<Self, FrameworkError> {
        logln!(
            "FmuTask::new: Attempting to load library from path: {}",
            path
        );
        let library = unsafe {
            Library::new(path.clone())
                .map_err(|e| FrameworkError::LibloadingError(e.to_string()))?
        };
        logln!("FmuTask::new: Library loaded successfully.");

        let mut parameters = HashMap::new();
        parameters.insert("gain".to_string(), Parameter::Float(1.0));

        // A named-signal model keeps its state inside the library and takes one step of time at a
        // time; the legacy model computes one output from the absolute time of the step.
        let step_fn = unsafe {
            library
                .get::<unsafe extern "C" fn(f64)>(b"fmu_step")
                .ok()
                .map(|symbol| std::mem::transmute(symbol))
        };
        let outputs_list = unsafe {
            library
                .get::<unsafe extern "C" fn(*mut u8, usize) -> usize>(b"fmu_outputs")
                .ok()
                .map(|symbol| std::mem::transmute(symbol))
        };

        if let (Some(step_fn), Some(outputs_list)) = (step_fn, outputs_list) {
            let output_names = unsafe { fmu_names(&outputs_list) };
            if output_names.is_empty() {
                return Err(FrameworkError::LibloadingError(format!(
                    "the model {path} names no output"
                )));
            }
            let set_fn = unsafe {
                library
                    .get::<unsafe extern "C" fn(*const std::os::raw::c_char, f64)>(b"fmu_set_input")
                    .ok()
                    .map(|symbol| std::mem::transmute(symbol))
            };
            let get_fn = unsafe {
                library
                    .get::<unsafe extern "C" fn(*const std::os::raw::c_char) -> f64>(
                        b"fmu_get_output",
                    )
                    .ok()
                    .map(|symbol| std::mem::transmute(symbol))
            };
            if get_fn.is_none() {
                return Err(FrameworkError::LibloadingError(format!(
                    "the model {path} names its outputs but has no fmu_get_output"
                )));
            }
            let input_names = unsafe {
                library
                    .get::<unsafe extern "C" fn(*mut u8, usize) -> usize>(b"fmu_inputs")
                    .ok()
                    .map(|symbol| std::mem::transmute(symbol))
            }
            .map(|list| unsafe { fmu_names(&list) })
            .unwrap_or_default();

            let mut inputs = HashMap::new();
            for input in &input_names {
                inputs.insert(input.clone(), 0.0);
            }
            let mut outputs = HashMap::new();
            for output in &output_names {
                outputs.insert(output.clone(), f64::NAN);
            }
            logln!(
                "FmuTask::new: {} carries {} inputs and {} outputs.",
                name,
                inputs.len(),
                outputs.len()
            );
            return Ok(FmuTask {
                name,
                inputs,
                outputs,
                _library: library,
                do_step_fn: None,
                step_fn: Some(step_fn),
                set_fn,
                get_fn,
                last_time: Duration::from_secs(0),
                parameters,
            });
        }

        let do_step_fn = unsafe {
            library
                .get::<unsafe extern "C" fn(f64) -> f64>(b"do_step")
                .map_err(|e| FrameworkError::LibloadingError(e.to_string()))
                .map(|symbol| std::mem::transmute(symbol))?
        };

        let mut inputs = HashMap::new();
        inputs.insert("input_var".to_string(), 0.0);
        let mut outputs = HashMap::new();
        outputs.insert("output_var".to_string(), 0.0);

        Ok(FmuTask {
            name,
            inputs,
            outputs,
            _library: library,
            do_step_fn: Some(do_step_fn),
            step_fn: None,
            set_fn: None,
            get_fn: None,
            last_time: Duration::from_secs(0),
            parameters,
        })
    }
}

#[async_trait]
impl SimulationTask for FmuTask {
    async fn execute(&mut self, current_time: Duration) -> Result<(), FrameworkError> {
        logln!("  Executing FMU Task {}: {:?}", self.name, current_time);
        if let Some(step_fn) = &self.step_fn {
            // Hand every input to the model before it steps, then read every output back: the two
            // halves of the ABI are symmetric, and a model that names an output must answer for it.
            if let Some(set_fn) = &self.set_fn {
                for (name, value) in &self.inputs {
                    let Ok(name) = std::ffi::CString::new(name.as_str()) else {
                        continue;
                    };
                    unsafe { set_fn(name.as_ptr(), *value) };
                }
            }
            let step = current_time.saturating_sub(self.last_time);
            self.last_time = current_time;
            unsafe { step_fn(step.as_secs_f64()) };
            if let Some(get_fn) = &self.get_fn {
                let names: Vec<String> = self.outputs.keys().cloned().collect();
                for name in names {
                    let Ok(c_name) = std::ffi::CString::new(name.as_str()) else {
                        continue;
                    };
                    let value = unsafe { get_fn(c_name.as_ptr()) };
                    self.outputs.insert(name, value);
                }
            }
            return Ok(());
        }

        if let Some(do_step_fn) = &self.do_step_fn {
            let output = unsafe { do_step_fn(current_time.as_secs_f64()) };
            if let Some(output_val) = self.outputs.get_mut("output_var") {
                *output_val = output;
            }
        }
        Ok(())
    }

    fn get_inputs(&self) -> Vec<String> {
        self.inputs.keys().cloned().collect()
    }

    fn get_outputs(&self) -> Vec<String> {
        self.outputs.keys().cloned().collect()
    }

    fn set_input(&mut self, name: &str, value: f64) {
        self.inputs.insert(name.to_string(), value);
    }

    fn get_output_value(&self, name: &str) -> Option<f64> {
        self.outputs.get(name).cloned()
    }

    fn get_input_value(&self, name: &str) -> Option<f64> {
        self.inputs.get(name).cloned()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_parameters(&self) -> HashMap<String, Parameter> {
        self.parameters.clone()
    }

    fn set_parameter(&mut self, name: &str, value: Parameter) -> Result<(), FrameworkError> {
        self.parameters.insert(name.to_string(), value);
        Ok(())
    }
}

// Define a trait for I/O tasks
#[async_trait]
pub trait IoTask: SimulationTask {
    // Specific I/O methods can be added here later
    async fn initialize_io(&mut self) -> Result<(), FrameworkError>;
    async fn read_io(&mut self) -> Result<(), FrameworkError>;
    async fn write_io(&mut self) -> Result<(), FrameworkError>;
}

// Placeholder for GPIO Task
pub struct GpioTask {
    name: String,
    inputs: HashMap<String, f64>,
    outputs: HashMap<String, f64>,
    pins: Vec<u8>,
    parameters: HashMap<String, Parameter>,
}

impl GpioTask {
    pub fn new(name: String, pins: Vec<u8>) -> Self {
        let mut parameters = HashMap::new();
        parameters.insert("pins".to_string(), Parameter::String(format!("{:?}", pins)));
        GpioTask {
            name,
            inputs: HashMap::new(),
            outputs: HashMap::new(),
            pins,
            parameters,
        }
    }
}

#[async_trait]
impl SimulationTask for GpioTask {
    async fn execute(&mut self, _current_time: Duration) -> Result<(), FrameworkError> {
        println!("  Executing GPIO Task {}", self.name);
        // Call trait methods explicitly
        let _ = <Self as IoTask>::read_io(self).await?;
        // Process inputs if any
        let _ = <Self as IoTask>::write_io(self).await?;
        Ok(())
    }

    fn get_inputs(&self) -> Vec<String> {
        self.inputs.keys().cloned().collect()
    }

    fn get_outputs(&self) -> Vec<String> {
        self.outputs.keys().cloned().collect()
    }

    fn set_input(&mut self, name: &str, value: f64) {
        self.inputs.insert(name.to_string(), value);
    }

    fn get_output_value(&self, name: &str) -> Option<f64> {
        self.outputs.get(name).cloned()
    }

    fn get_input_value(&self, name: &str) -> Option<f64> {
        self.inputs.get(name).cloned()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_parameters(&self) -> HashMap<String, Parameter> {
        self.parameters.clone()
    }

    fn set_parameter(&mut self, name: &str, value: Parameter) -> Result<(), FrameworkError> {
        match name {
            "pins" => {
                if let Parameter::String(s) = value {
                    // Attempt to parse the string back into a Vec<u8>
                    // This is a simplified parsing and might need more robust error handling
                    let parsed_pins: Result<Vec<u8>, _> = s
                        .trim_matches(|c| c == '[' || c == ']')
                        .split(',')
                        .map(|s| s.trim().parse::<u8>())
                        .collect();
                    match parsed_pins {
                        Ok(pins) => {
                            self.pins = pins;
                            self.parameters
                                .insert(name.to_string(), Parameter::String(s));
                            Ok(())
                        }
                        Err(_) => Err(FrameworkError::TaskExecutionError(format!(
                            "Invalid value for pins parameter: {}",
                            s
                        ))),
                    }
                } else {
                    Err(FrameworkError::TaskExecutionError(
                        "Pins parameter expects a string value.".to_string(),
                    ))
                }
            }
            _ => Err(FrameworkError::TaskExecutionError(format!(
                "Parameter '{}' not found for GPIO task '{}'.",
                name, self.name
            ))),
        }
    }
}

#[async_trait]
impl IoTask for GpioTask {
    async fn initialize_io(&mut self) -> Result<(), FrameworkError> {
        println!(
            "    GPIO Task {} initialized for pins: {:?}",
            self.name, self.pins
        );
        Ok(())
    }
    async fn read_io(&mut self) -> Result<(), FrameworkError> {
        println!(
            "    GPIO Task {} reading inputs from pins: {:?}",
            self.name, self.pins
        );
        // Simulate reading GPIO pins
        Ok(())
    }
    async fn write_io(&mut self) -> Result<(), FrameworkError> {
        println!(
            "    GPIO Task {} writing outputs to pins: {:?}",
            self.name, self.pins
        );
        // Simulate writing to GPIO pins
        Ok(())
    }
}

/// A byte stream that a link uses: a serial port, or a pseudo-terminal for a bench without hardware.
trait Link: std::io::Read + std::io::Write + Send {}
impl<T: std::io::Read + std::io::Write + Send> Link for T {}

/// Opens a pseudo-terminal in raw mode, for a bench that has no serial device.
///
/// A pseudo-terminal has no baud rate, and the serial layer of macOS therefore refuses to open one
/// (it sets the rate with an ioctl that a pseudo-terminal does not answer). The bytes of the link
/// do not need a rate when both ends are programs on one machine, so the fallback opens the same
/// path as a plain file and puts it in raw mode itself.
fn open_raw(path: &str) -> Result<std::fs::File, std::io::Error> {
    use std::os::unix::io::FromRawFd;
    let name = std::ffi::CString::new(path)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "a path with a nul"))?;
    // SAFETY: the path is a C string that lives through the call, and the flags are the ones that a
    // terminal needs: read and write, no controlling terminal, and a read that returns instead of
    // waiting.
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor that no other value owns yet.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    // SAFETY: `termios` is a plain struct that `tcgetattr` fills, and `cfmakeraw` and `tcsetattr`
    // only read it and write the same descriptor.
    unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut termios) == 0 {
            termios.c_cflag |= libc::CREAD | libc::CLOCAL;
            libc::cfmakeraw(&mut termios);
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &termios);
        }
    }
    Ok(file)
}

/// Refuses the fallback where no pseudo-terminal exists.
#[cfg(not(unix))]
fn open_raw(_path: &str) -> Result<std::fs::File, std::io::Error> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no pseudo-terminal on this platform",
    ))
}

/// A serial link that carries one frame per step (REQ-HIL-LINK).
///
/// The task writes one frame for each step, with the input of each signal that the configuration
/// names, and it reads each whole frame that arrives. A task with no signal relays nothing, and it
/// opens no port: the configuration of a plant that only simulates needs none.
pub struct SerialTask {
    name: String,
    inputs: HashMap<String, f64>,
    outputs: HashMap<String, f64>,
    port: String,
    baud_rate: u32,
    signals: Vec<String>,
    read_signals: Vec<String>,
    // A port is not `Sync`, and the loop holds every task behind a shared reference, so the port
    // sits in a mutex. Each step takes it for one short read with a timeout and one write.
    link: Option<std::sync::Mutex<Box<dyn Link>>>,
    decoder: Decoder,
    seq: u32,
    started: std::time::Instant,
    tx_frames: u64,
    tx_errors: u64,
    read_timeout: std::time::Duration,
    solicited: bool,
    /// A whole frame arrived since the last write. A solicited link writes only when it holds one.
    heard: bool,
    /// The bytes of a frame that the wire has not taken yet.
    ///
    /// A pseudo-terminal, and a USB serial port, refuse a write when the buffer on the other side
    /// is full. A frame that is cut in half is worse than a frame that is late: the decoder of the
    /// target spends a CRC failure and a resynchronisation on a fault that carries no information,
    /// and a demonstration that counts faults sees a wire that lies. So the task writes from this
    /// queue and gives up the *step*, not the frame, when the wire refuses.
    pending: Vec<u8>,
    parameters: HashMap<String, Parameter>,
}

impl SerialTask {
    pub fn new(name: String, port: String, baud_rate: u32) -> Self {
        SerialTask::with_signals(name, port, baud_rate, Vec::new())
    }

    /// Gives the link with the order of the signals of its frames.
    pub fn with_signals(name: String, port: String, baud_rate: u32, signals: Vec<String>) -> Self {
        SerialTask::with_read_signals(name, port, baud_rate, signals, Vec::new())
    }

    /// Gives the link with the order of the signals that it writes and the ones that it reads.
    pub fn with_read_signals(
        name: String,
        port: String,
        baud_rate: u32,
        signals: Vec<String>,
        read_signals: Vec<String>,
    ) -> Self {
        let mut parameters = HashMap::new();
        parameters.insert("port".to_string(), Parameter::String(port.clone()));
        parameters.insert(
            "baud_rate".to_string(),
            Parameter::Integer(baud_rate as i64),
        );
        let read_signals = if read_signals.is_empty() {
            signals.clone()
        } else {
            read_signals
        };
        let mut outputs = HashMap::new();
        for signal in &read_signals {
            outputs.insert(signal.clone(), 0.0);
        }
        for name in ["rx_frames", "rx_errors", "age_ms", "tx_frames"] {
            outputs.insert(name.to_string(), 0.0);
        }
        SerialTask {
            name,
            inputs: HashMap::new(),
            outputs,
            port,
            baud_rate,
            signals,
            read_signals,
            link: None,
            decoder: Decoder::new(),
            seq: 0,
            started: std::time::Instant::now(),
            tx_frames: 0,
            tx_errors: 0,
            read_timeout: std::time::Duration::from_millis(5),
            solicited: false,
            heard: false,
            pending: Vec::new(),
            parameters,
        }
    }

    /// Makes the link answer only the frames that it receives (REQ-HIL-SOLICITED).
    pub fn solicited(mut self, solicited: bool) -> Self {
        self.solicited = solicited;
        self
    }

    /// Sets the time that one read waits for the next byte.
    pub fn read_timeout_ms(mut self, milliseconds: u64) -> Self {
        self.read_timeout = std::time::Duration::from_millis(milliseconds);
        self
    }

    /// Gives the bytes that the link writes, or `None` when the configuration names no signal.
    fn frame_bytes(&mut self, t_us: u32) -> Result<Option<Vec<u8>>, FrameworkError> {
        if self.signals.is_empty() {
            return Ok(None);
        }
        let values: Vec<f32> = self
            .signals
            .iter()
            .map(|name| self.inputs.get(name).copied().unwrap_or(0.0) as f32)
            .collect();
        let frame = Frame {
            seq: self.seq,
            t_us,
            kind: KIND_STATE,
            flags: 0,
            values,
        };
        let bytes = frame.encode().map_err(FrameworkError::TaskExecutionError)?;
        self.seq = self.seq.wrapping_add(1);
        Ok(Some(bytes))
    }
}

impl SerialTask {
    /// Writes the health of the line into the outputs of the task, so that a step of the plant can
    /// log it with the signals (REQ-HIL-LINK).
    fn publish_counters(&mut self) {
        let counters = self.decoder.counters();
        self.outputs
            .insert("rx_frames".to_string(), counters.frames as f64);
        self.outputs.insert(
            "rx_errors".to_string(),
            (counters.crc_errors + counters.resyncs) as f64,
        );
        self.outputs.insert(
            "age_ms".to_string(),
            self.decoder
                .age()
                .map(|age| age.as_secs_f64() * 1000.0)
                .unwrap_or(f64::MAX),
        );
        self.outputs
            .insert("tx_frames".to_string(), self.tx_frames as f64);
    }
}

#[async_trait]
impl SimulationTask for SerialTask {
    async fn execute(&mut self, _current_time: Duration) -> Result<(), FrameworkError> {
        // The loop reads each I/O task before the graph runs and writes each after it, so the link
        // keeps one read and one write for each step.
        logln!("  Executing Serial Task {}", self.name);
        Ok(())
    }

    fn get_inputs(&self) -> Vec<String> {
        self.inputs.keys().cloned().collect()
    }

    fn get_outputs(&self) -> Vec<String> {
        self.outputs.keys().cloned().collect()
    }

    fn set_input(&mut self, name: &str, value: f64) {
        self.inputs.insert(name.to_string(), value);
    }

    fn get_output_value(&self, name: &str) -> Option<f64> {
        self.outputs.get(name).cloned()
    }

    fn get_input_value(&self, name: &str) -> Option<f64> {
        self.inputs.get(name).cloned()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_parameters(&self) -> HashMap<String, Parameter> {
        self.parameters.clone()
    }

    fn set_parameter(&mut self, name: &str, value: Parameter) -> Result<(), FrameworkError> {
        match name {
            "port" => {
                if let Parameter::String(s) = value {
                    self.port = s.clone();
                    self.parameters
                        .insert(name.to_string(), Parameter::String(s));
                    Ok(())
                } else {
                    Err(FrameworkError::TaskExecutionError(
                        "Port parameter expects a string value.".to_string(),
                    ))
                }
            }
            "baud_rate" => {
                if let Parameter::Integer(i) = value {
                    self.baud_rate = i as u32;
                    self.parameters
                        .insert(name.to_string(), Parameter::Integer(i));
                    Ok(())
                } else {
                    Err(FrameworkError::TaskExecutionError(
                        "Baud rate parameter expects an integer value.".to_string(),
                    ))
                }
            }
            _ => Err(FrameworkError::TaskExecutionError(format!(
                "Parameter '{}' not found for Serial task '{}'.",
                name, self.name
            ))),
        }
    }
}

#[async_trait]
impl IoTask for SerialTask {
    async fn initialize_io(&mut self) -> Result<(), FrameworkError> {
        if self.signals.is_empty() && self.read_signals.is_empty() {
            logln!(
                "    Serial Task {} names no signal; it relays nothing.",
                self.name
            );
            return Ok(());
        }
        let link: Box<dyn Link> = match serialport::new(&self.port, self.baud_rate)
            .timeout(self.read_timeout)
            .open()
        {
            Ok(port) => Box::new(port),
            Err(serial_error) => match open_raw(&self.port) {
                Ok(file) => {
                    logln!(
                        "    Serial Task {} opened {} as a raw stream: a pseudo-terminal has no rate.",
                        self.name,
                        self.port
                    );
                    Box::new(file)
                }
                Err(_) => {
                    return Err(FrameworkError::TaskExecutionError(format!(
                        "Serial Task {} cannot open {}: {serial_error}",
                        self.name, self.port
                    )))
                }
            },
        };
        self.link = Some(std::sync::Mutex::new(link));
        logln!(
            "    Serial Task {} opened {} at {} baud with {} signals.",
            self.name,
            self.port,
            self.baud_rate,
            self.signals.len()
        );
        Ok(())
    }

    async fn read_io(&mut self) -> Result<(), FrameworkError> {
        if self.read_signals.is_empty() {
            logln!(
                "    Serial Task {} reading inputs from port {}.",
                self.name,
                self.port
            );
            return Ok(());
        }
        if let Some(link) = self.link.as_ref() {
            let mut link = link.lock().map_err(|_| {
                FrameworkError::TaskExecutionError(format!(
                    "Serial Task {} lost its port lock.",
                    self.name
                ))
            })?;
            let mut buffer = [0u8; 256];
            loop {
                match link.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        // The decoder, the signals and the counters are fields of the task, so the
                        // read can decode as it goes instead of holding every byte of the step.
                        let mut whole = false;
                        for frame in self.decoder.push(&buffer[..count]) {
                            if frame.values.len() != self.read_signals.len() {
                                continue;
                            }
                            whole = true;
                            self.heard = true;
                            for (name, value) in self.read_signals.iter().zip(frame.values.iter()) {
                                self.outputs.insert(name.clone(), f64::from(*value));
                            }
                        }
                        // A solicited link wants one whole frame, and the line is silent after it:
                        // waiting for the read timeout would spend the step of the loop on that
                        // silence (REQ-HIL-SOLICITED).
                        if self.solicited && whole {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => break,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(FrameworkError::IoError(e)),
                }
            }
        }
        self.publish_counters();
        Ok(())
    }

    async fn write_io(&mut self) -> Result<(), FrameworkError> {
        if self.signals.is_empty() {
            logln!(
                "    Serial Task {} writing outputs to port {}.",
                self.name,
                self.port
            );
            return Ok(());
        }
        // A solicited link is silent until it hears the target: the target asked, and the step
        // answers it. A broadcast link writes every step. A frame that is still on its way out is
        // finished first: the step can end early, the frame cannot end in the middle.
        if self.pending.is_empty() {
            if self.solicited && !self.heard {
                return Ok(());
            }
            let t_us = self.started.elapsed().as_micros() as u32;
            match self.frame_bytes(t_us)? {
                Some(bytes) => self.pending = bytes,
                None => return Ok(()),
            }
        }
        if let Some(link) = self.link.as_ref() {
            let mut link = link.lock().map_err(|_| {
                FrameworkError::TaskExecutionError(format!(
                    "Serial Task {} lost its port lock.",
                    self.name
                ))
            })?;
            let mut written = 0usize;
            while written < self.pending.len() {
                match link.write(&self.pending[written..]) {
                    Ok(0) => break, // The wire took nothing; it may take the rest next step.
                    Ok(count) => written += count,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        // The frame cannot be finished, and a broken frame must not be half sent:
                        // the queue goes, the counter says so, and the next step starts clean.
                        self.pending.clear();
                        self.tx_errors = self.tx_errors.wrapping_add(1);
                        eprintln!("Serial Task {} cannot write: {e}", self.name);
                        return Ok(());
                    }
                }
            }
            self.pending.drain(..written);
            if self.pending.is_empty() {
                self.heard = false;
                self.tx_frames = self.tx_frames.wrapping_add(1);
                logln!(
                    "    Serial Task {} wrote frame {} ({} bytes).",
                    self.name,
                    self.seq.wrapping_sub(1),
                    frame_len(self.signals.len())
                );
            }
        }
        Ok(())
    }
}

/// A framed link over UDP (REQ-HIL-LINK, REQ-HIL-UDP).
///
/// The twin of [`SerialTask`]: one datagram carries one whole frame, so a read is atomic and the
/// task keeps no queue of half-written bytes. It deliberately does not `connect` the socket: the
/// peer of a module behind a published port answers from an address that is not the one the
/// datagram was sent to, and a connected socket drops those answers. The remote is resolved once,
/// when the task starts, so a step does not pay for a name lookup.
pub struct UdpTask {
    name: String,
    inputs: HashMap<String, f64>,
    outputs: HashMap<String, f64>,
    socket: Option<tokio::net::UdpSocket>,
    local_addr: String,
    remote_addr: String,
    remote: Option<std::net::SocketAddr>,
    /// The order of the signals in each frame that the task writes (REQ-HIL-LINK). A link without
    /// signals writes nothing.
    signals: Vec<String>,
    /// The order of the signals in each frame that the task reads (REQ-HIL-LINK). Empty means that
    /// the link reads the frames it writes, which is the case of a symmetric link.
    read_signals: Vec<String>,
    /// True for a link that answers instead of broadcasting: it writes a frame only in a step in
    /// which it received one (REQ-HIL-SOLICITED).
    solicited: bool,
    /// A whole frame arrived since the last write. A solicited link writes only when it holds one.
    heard: bool,
    decoder: Decoder,
    seq: u32,
    started: std::time::Instant,
    tx_frames: u64,
    tx_errors: u64,
    parameters: HashMap<String, Parameter>,
}

impl UdpTask {
    pub fn new(name: String, local_addr: String, remote_addr: String) -> Self {
        UdpTask::with_signals(name, local_addr, remote_addr, Vec::new())
    }

    /// Gives the link with the order of the signals of its frames.
    pub fn with_signals(
        name: String,
        local_addr: String,
        remote_addr: String,
        signals: Vec<String>,
    ) -> Self {
        UdpTask::with_read_signals(name, local_addr, remote_addr, signals, Vec::new())
    }

    /// Gives the link with the order of the signals that it writes and the ones that it reads.
    pub fn with_read_signals(
        name: String,
        local_addr: String,
        remote_addr: String,
        signals: Vec<String>,
        read_signals: Vec<String>,
    ) -> Self {
        let mut parameters = HashMap::new();
        parameters.insert(
            "local_addr".to_string(),
            Parameter::String(local_addr.clone()),
        );
        parameters.insert(
            "remote_addr".to_string(),
            Parameter::String(remote_addr.clone()),
        );
        let read_signals = if read_signals.is_empty() {
            signals.clone()
        } else {
            read_signals
        };
        let mut outputs = HashMap::new();
        for signal in &read_signals {
            outputs.insert(signal.clone(), 0.0);
        }
        for name in ["rx_frames", "rx_errors", "age_ms", "tx_frames"] {
            outputs.insert(name.to_string(), 0.0);
        }
        UdpTask {
            name,
            inputs: HashMap::new(),
            outputs,
            socket: None,
            local_addr,
            remote_addr,
            remote: None,
            signals,
            read_signals,
            solicited: false,
            heard: false,
            decoder: Decoder::new(),
            seq: 0,
            started: std::time::Instant::now(),
            tx_frames: 0,
            tx_errors: 0,
            parameters,
        }
    }

    /// Makes the link answer only the frames that it receives (REQ-HIL-SOLICITED).
    pub fn solicited(mut self, solicited: bool) -> Self {
        self.solicited = solicited;
        self
    }

    /// Gives the bytes that the link writes, or `None` when the configuration names no signal.
    fn frame_bytes(&mut self, t_us: u32) -> Result<Option<Vec<u8>>, FrameworkError> {
        if self.signals.is_empty() {
            return Ok(None);
        }
        let values: Vec<f32> = self
            .signals
            .iter()
            .map(|name| self.inputs.get(name).copied().unwrap_or(0.0) as f32)
            .collect();
        let frame = Frame {
            seq: self.seq,
            t_us,
            kind: KIND_STATE,
            flags: 0,
            values,
        };
        let bytes = frame.encode().map_err(FrameworkError::TaskExecutionError)?;
        self.seq = self.seq.wrapping_add(1);
        Ok(Some(bytes))
    }

    /// Writes the health of the link into the outputs, for the CSV log and the web page.
    fn publish_counters(&mut self) {
        let counters = self.decoder.counters();
        self.outputs
            .insert("rx_frames".to_string(), counters.frames as f64);
        self.outputs.insert(
            "rx_errors".to_string(),
            (counters.crc_errors + counters.resyncs) as f64,
        );
        self.outputs.insert(
            "age_ms".to_string(),
            self.decoder
                .age()
                .map(|age| age.as_secs_f64() * 1000.0)
                .unwrap_or(f64::MAX),
        );
        self.outputs
            .insert("tx_frames".to_string(), self.tx_frames as f64);
    }
}

#[async_trait]
impl SimulationTask for UdpTask {
    async fn execute(&mut self, _current_time: Duration) -> Result<(), FrameworkError> {
        // The loop reads each I/O task before the graph runs and writes each after it, so the link
        // keeps one read and one write for each step.
        logln!("  Executing UDP Task {}", self.name);
        Ok(())
    }

    fn get_inputs(&self) -> Vec<String> {
        self.inputs.keys().cloned().collect()
    }

    fn get_outputs(&self) -> Vec<String> {
        self.outputs.keys().cloned().collect()
    }

    fn set_input(&mut self, name: &str, value: f64) {
        self.inputs.insert(name.to_string(), value);
    }

    fn get_output_value(&self, name: &str) -> Option<f64> {
        self.outputs.get(name).cloned()
    }

    fn get_input_value(&self, name: &str) -> Option<f64> {
        self.inputs.get(name).cloned()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_parameters(&self) -> HashMap<String, Parameter> {
        self.parameters.clone()
    }

    fn set_parameter(&mut self, name: &str, value: Parameter) -> Result<(), FrameworkError> {
        match name {
            "local_addr" => {
                if let Parameter::String(s) = value {
                    self.local_addr = s.clone();
                    self.parameters
                        .insert(name.to_string(), Parameter::String(s));
                    Ok(())
                } else {
                    Err(FrameworkError::TaskExecutionError(
                        "Local address parameter expects a string value.".to_string(),
                    ))
                }
            }
            "remote_addr" => {
                if let Parameter::String(s) = value {
                    self.remote_addr = s.clone();
                    self.parameters
                        .insert(name.to_string(), Parameter::String(s));
                    Ok(())
                } else {
                    Err(FrameworkError::TaskExecutionError(
                        "Remote address parameter expects a string value.".to_string(),
                    ))
                }
            }
            _ => Err(FrameworkError::TaskExecutionError(format!(
                "Parameter '{}' not found for UDP task '{}'.",
                name, self.name
            ))),
        }
    }
}

#[async_trait]
impl IoTask for UdpTask {
    async fn initialize_io(&mut self) -> Result<(), FrameworkError> {
        if self.signals.is_empty() && self.read_signals.is_empty() {
            logln!(
                "    UDP Task {} names no signal; it relays nothing.",
                self.name
            );
            return Ok(());
        }
        let socket = tokio::net::UdpSocket::bind(&self.local_addr)
            .await
            .map_err(FrameworkError::IoError)?;
        let remote = tokio::net::lookup_host(self.remote_addr.as_str())
            .await
            .map_err(FrameworkError::IoError)?
            .next()
            .ok_or_else(|| {
                FrameworkError::TaskExecutionError(format!(
                    "UDP Task {} cannot resolve {}",
                    self.name, self.remote_addr
                ))
            })?;
        self.socket = Some(socket);
        self.remote = Some(remote);
        logln!(
            "    UDP Task {} bound {} and sends to {} with {} signals.",
            self.name,
            self.local_addr,
            self.remote_addr,
            self.signals.len()
        );
        Ok(())
    }

    async fn read_io(&mut self) -> Result<(), FrameworkError> {
        if self.read_signals.is_empty() {
            logln!(
                "    UDP Task {} reading inputs on {}.",
                self.name,
                self.local_addr
            );
            return Ok(());
        }
        if let Some(socket) = &self.socket {
            let mut buffer = [0u8; 1024];
            loop {
                match socket.try_recv_from(&mut buffer) {
                    Ok((count, _from)) => {
                        // One datagram is one frame, so there is nothing to hold over: a datagram
                        // that does not decode is a fault of the sender or of the network, and the
                        // decoder counts it as one.
                        for frame in self.decoder.push(&buffer[..count]) {
                            if frame.values.len() != self.read_signals.len() {
                                continue;
                            }
                            self.heard = true;
                            for (name, value) in self.read_signals.iter().zip(frame.values.iter()) {
                                self.outputs.insert(name.clone(), f64::from(*value));
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(FrameworkError::IoError(e)),
                }
            }
        }
        self.publish_counters();
        Ok(())
    }

    async fn write_io(&mut self) -> Result<(), FrameworkError> {
        if self.signals.is_empty() {
            logln!(
                "    UDP Task {} writing outputs on {}.",
                self.name,
                self.local_addr
            );
            return Ok(());
        }
        // A solicited link is silent until it hears the peer, and a broadcast link writes every
        // step: one datagram is one frame, so there is never a frame to finish first.
        if self.solicited && !self.heard {
            return Ok(());
        }
        let t_us = self.started.elapsed().as_micros() as u32;
        let Some(bytes) = self.frame_bytes(t_us)? else {
            return Ok(());
        };
        if let (Some(socket), Some(remote)) = (&self.socket, self.remote) {
            match socket.send_to(&bytes, remote).await {
                Ok(_) => {
                    self.heard = false;
                    self.tx_frames = self.tx_frames.wrapping_add(1);
                    logln!(
                        "    UDP Task {} wrote frame {} ({} bytes).",
                        self.name,
                        self.seq.wrapping_sub(1),
                        bytes.len()
                    );
                }
                Err(e) => {
                    // One datagram is one frame: a datagram that the socket refused is dropped, not
                    // half sent, and the counter says so.
                    self.tx_errors = self.tx_errors.wrapping_add(1);
                    eprintln!("UDP Task {} cannot send to {}: {e}", self.name, remote);
                }
            }
        }
        Ok(())
    }
}

/// Placeholder for Analog Input/Output Task.
pub struct AnalogTask {
    name: String,
    inputs: HashMap<String, f64>,
    outputs: HashMap<String, f64>,
    channels: Vec<u8>,
    is_input: bool,
    sampling_rate_hz: Option<u32>,
    parameters: HashMap<String, Parameter>,
}

impl AnalogTask {
    pub fn new(
        name: String,
        channels: Vec<u8>,
        is_input: bool,
        sampling_rate_hz: Option<u32>,
    ) -> Self {
        let mut parameters = HashMap::new();
        parameters.insert(
            "channels".to_string(),
            Parameter::String(format!("{:?}", channels)),
        );
        parameters.insert("is_input".to_string(), Parameter::Boolean(is_input));
        if let Some(rate) = sampling_rate_hz {
            parameters.insert(
                "sampling_rate_hz".to_string(),
                Parameter::Integer(rate as i64),
            );
        }
        AnalogTask {
            name,
            inputs: HashMap::new(),
            outputs: HashMap::new(),
            channels,
            is_input,
            sampling_rate_hz,
            parameters,
        }
    }
}

#[async_trait]
impl SimulationTask for AnalogTask {
    async fn execute(&mut self, _current_time: Duration) -> Result<(), FrameworkError> {
        println!("  Executing Analog Task {}", self.name);
        if self.is_input {
            let _ = <Self as IoTask>::read_io(self).await?;
        } else {
            let _ = <Self as IoTask>::write_io(self).await?;
        }
        Ok(())
    }

    fn get_inputs(&self) -> Vec<String> {
        self.inputs.keys().cloned().collect()
    }

    fn get_outputs(&self) -> Vec<String> {
        self.outputs.keys().cloned().collect()
    }

    fn set_input(&mut self, name: &str, value: f64) {
        self.inputs.insert(name.to_string(), value);
    }

    fn get_output_value(&self, name: &str) -> Option<f64> {
        self.outputs.get(name).cloned()
    }

    fn get_input_value(&self, name: &str) -> Option<f64> {
        self.inputs.get(name).cloned()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_parameters(&self) -> HashMap<String, Parameter> {
        self.parameters.clone()
    }

    fn set_parameter(&mut self, name: &str, value: Parameter) -> Result<(), FrameworkError> {
        match name {
            "channels" => {
                if let Parameter::String(s) = value {
                    // Attempt to parse the string back into a Vec<u8>
                    // This is a simplified parsing and might need more robust error handling
                    let parsed_channels: Result<Vec<u8>, _> = s
                        .trim_matches(|c| c == '[' || c == ']')
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(|s| s.trim().parse::<u8>())
                        .collect();
                    match parsed_channels {
                        Ok(channels) => {
                            self.channels = channels;
                            self.parameters
                                .insert(name.to_string(), Parameter::String(s));
                            Ok(())
                        }
                        Err(_) => Err(FrameworkError::TaskExecutionError(format!(
                            "Invalid value for channels parameter: {}",
                            s
                        ))),
                    }
                } else {
                    Err(FrameworkError::TaskExecutionError(
                        "Channels parameter expects a string value.".to_string(),
                    ))
                }
            }
            "is_input" => {
                if let Parameter::Boolean(b) = value {
                    self.is_input = b;
                    self.parameters
                        .insert(name.to_string(), Parameter::Boolean(b));
                    Ok(())
                } else {
                    Err(FrameworkError::TaskExecutionError(
                        "Is input parameter expects a boolean value.".to_string(),
                    ))
                }
            }
            "sampling_rate_hz" => {
                if let Parameter::Integer(i) = value {
                    self.sampling_rate_hz = Some(i as u32);
                    self.parameters
                        .insert(name.to_string(), Parameter::Integer(i));
                    Ok(())
                } else if let Parameter::Float(f) = value {
                    self.sampling_rate_hz = Some(f as u32);
                    self.parameters
                        .insert(name.to_string(), Parameter::Float(f));
                    Ok(())
                } else {
                    Err(FrameworkError::TaskExecutionError(
                        "Sampling rate parameter expects an integer or float value.".to_string(),
                    ))
                }
            }
            _ => Err(FrameworkError::TaskExecutionError(format!(
                "Parameter '{}' not found for Analog task '{}'.",
                name, self.name
            ))),
        }
    }
}

#[async_trait]
impl IoTask for AnalogTask {
    async fn initialize_io(&mut self) -> Result<(), FrameworkError> {
        println!(
            "    Analog Task {} initialized for channels: {:?}. Is input: {}.",
            self.name, self.channels, self.is_input
        );
        Ok(())
    }
    async fn read_io(&mut self) -> Result<(), FrameworkError> {
        println!(
            "    Analog Task {} reading inputs from channels: {:?}",
            self.name, self.channels
        );
        // Simulate reading analog data
        Ok(())
    }
    async fn write_io(&mut self) -> Result<(), FrameworkError> {
        println!(
            "    Analog Task {} writing outputs to channels: {:?}",
            self.name, self.channels
        );
        // Simulate writing analog data
        Ok(())
    }
}

/// Placeholder for Modbus TCP Task.
pub struct ModbusTcpTask {
    name: String,
    inputs: HashMap<String, f64>,
    outputs: HashMap<String, f64>,
    ip_address: String,
    port: u16,
    parameters: HashMap<String, Parameter>,
}

impl ModbusTcpTask {
    pub fn new(name: String, ip_address: String, port: u16) -> Self {
        let mut parameters = HashMap::new();
        parameters.insert(
            "ip_address".to_string(),
            Parameter::String(ip_address.clone()),
        );
        parameters.insert("port".to_string(), Parameter::Integer(port as i64));
        ModbusTcpTask {
            name,
            inputs: HashMap::new(),
            outputs: HashMap::new(),
            ip_address,
            port,
            parameters,
        }
    }
}

#[async_trait]
impl SimulationTask for ModbusTcpTask {
    async fn execute(&mut self, _current_time: Duration) -> Result<(), FrameworkError> {
        println!("  Executing Modbus TCP Task {}", self.name);
        let _ = <Self as IoTask>::read_io(self).await?;
        let _ = <Self as IoTask>::write_io(self).await?;
        Ok(())
    }

    fn get_inputs(&self) -> Vec<String> {
        self.inputs.keys().cloned().collect()
    }

    fn get_outputs(&self) -> Vec<String> {
        self.outputs.keys().cloned().collect()
    }

    fn set_input(&mut self, name: &str, value: f64) {
        self.inputs.insert(name.to_string(), value);
    }

    fn get_output_value(&self, name: &str) -> Option<f64> {
        self.outputs.get(name).cloned()
    }

    fn get_input_value(&self, name: &str) -> Option<f64> {
        self.inputs.get(name).cloned()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_parameters(&self) -> HashMap<String, Parameter> {
        self.parameters.clone()
    }

    fn set_parameter(&mut self, name: &str, value: Parameter) -> Result<(), FrameworkError> {
        match name {
            "ip_address" => {
                if let Parameter::String(s) = value {
                    self.ip_address = s.clone();
                    self.parameters
                        .insert(name.to_string(), Parameter::String(s));
                    Ok(())
                } else {
                    Err(FrameworkError::TaskExecutionError(
                        "IP address parameter expects a string value.".to_string(),
                    ))
                }
            }
            "port" => {
                if let Parameter::Integer(i) = value {
                    self.port = i as u16;
                    self.parameters
                        .insert(name.to_string(), Parameter::Integer(i));
                    Ok(())
                } else {
                    Err(FrameworkError::TaskExecutionError(
                        "Port parameter expects an integer value.".to_string(),
                    ))
                }
            }
            _ => Err(FrameworkError::TaskExecutionError(format!(
                "Parameter '{}' not found for Modbus TCP task '{}'.",
                name, self.name
            ))),
        }
    }
}

#[async_trait]
impl IoTask for ModbusTcpTask {
    async fn initialize_io(&mut self) -> Result<(), FrameworkError> {
        println!(
            "    Modbus TCP Task {} initialized for {}:{}.",
            self.name, self.ip_address, self.port
        );
        Ok(())
    }
    async fn read_io(&mut self) -> Result<(), FrameworkError> {
        println!("    Modbus TCP Task {} reading data.", self.name);
        Ok(())
    }
    async fn write_io(&mut self) -> Result<(), FrameworkError> {
        println!("    Modbus TCP Task {} writing data.", self.name);
        Ok(())
    }
}

/// Placeholder for a custom user-defined task.
pub struct CustomTask {
    name: String,
    inputs: HashMap<String, f64>,
    outputs: HashMap<String, f64>,
    parameters: HashMap<String, Parameter>,
    // Add custom fields here
}

impl CustomTask {
    pub fn new(name: String) -> Self {
        CustomTask {
            name,
            inputs: HashMap::new(),
            outputs: HashMap::new(),
            parameters: HashMap::new(),
            // Initialize custom fields
        }
    }
}

#[async_trait]
impl SimulationTask for CustomTask {
    async fn execute(&mut self, current_time: Duration) -> Result<(), FrameworkError> {
        println!("  Executing Custom Task {}: {:?}", self.name, current_time);
        // Implement custom logic here
        // For example, update outputs based on inputs and current_time
        if let Some(output_val) = self.outputs.get_mut("custom_output") {
            *output_val = current_time.as_secs_f64() * 2.0;
        }
        Ok(())
    }

    fn get_inputs(&self) -> Vec<String> {
        self.inputs.keys().cloned().collect()
    }

    fn get_outputs(&self) -> Vec<String> {
        self.outputs.keys().cloned().collect()
    }

    fn set_input(&mut self, name: &str, value: f64) {
        self.inputs.insert(name.to_string(), value);
    }

    fn get_output_value(&self, name: &str) -> Option<f64> {
        self.outputs.get(name).cloned()
    }

    fn get_input_value(&self, name: &str) -> Option<f64> {
        self.inputs.get(name).cloned()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_name(&self) -> String {
        self.name.clone()
    }

    fn get_parameters(&self) -> HashMap<String, Parameter> {
        self.parameters.clone()
    }

    fn set_parameter(&mut self, name: &str, value: Parameter) -> Result<(), FrameworkError> {
        self.parameters.insert(name.to_string(), value);
        Ok(())
    }
}

impl warp::reject::Reject for FrameworkError {}

// Represents the type of dependency between tasks
#[derive(Clone)]
pub enum DependencyType {
    Direct(String),      // Direct data flow, e.g., "output_to_input"
    MemoryBlock(String), // Introduces a one-step delay, breaking causality
}

// Represents the simulation graph with tasks and their dependencies
pub struct SimulationGraph {
    graph: DiGraph<Arc<RwLock<Box<dyn SimulationTask>>>, DependencyType>,
    task_indices: HashMap<String, NodeIndex>,
}

impl Default for SimulationGraph {
    fn default() -> SimulationGraph {
        SimulationGraph::new()
    }
}

impl SimulationGraph {
    pub fn new() -> Self {
        SimulationGraph {
            graph: DiGraph::new(),
            task_indices: HashMap::new(),
        }
    }

    pub fn add_task(
        &mut self,
        name: String,
        task: Arc<RwLock<Box<dyn SimulationTask>>>,
    ) -> NodeIndex {
        let index = self.graph.add_node(task);
        self.task_indices.insert(name, index);
        index
    }

    pub fn add_dependency(
        &mut self,
        from_task_name: &str,
        to_task_name: &str,
        dep_type: DependencyType,
    ) -> Result<(), FrameworkError> {
        let &from_index =
            self.task_indices
                .get(from_task_name)
                .ok_or(FrameworkError::GraphError(format!(
                    "Task {} not found",
                    from_task_name
                )))?;
        let &to_index = self
            .task_indices
            .get(to_task_name)
            .ok_or(FrameworkError::GraphError(format!(
                "Task {} not found",
                to_task_name
            )))?;
        self.graph.add_edge(from_index, to_index, dep_type);
        Ok(())
    }

    /// Gives the dependencies that leave `node`, with the index of their target.
    pub fn successors(&self, node: NodeIndex) -> Vec<(NodeIndex, DependencyType)> {
        use petgraph::Direction;
        self.graph
            .neighbors_directed(node, Direction::Outgoing)
            .filter_map(|target| {
                self.graph
                    .find_edge(node, target)
                    .map(|edge| (target, self.graph[edge].clone()))
            })
            .collect()
    }

    pub fn get_execution_order(&self) -> Result<Vec<NodeIndex>, FrameworkError> {
        // Create a graph for topological sort that ignores memory block dependencies
        let mut graph_for_toposort = DiGraph::<(), ()>::new();
        for _node_idx in self.graph.node_indices() {
            graph_for_toposort.add_node(());
        }

        for edge_idx in self.graph.edge_indices() {
            let (u, v) = self.graph.edge_endpoints(edge_idx).unwrap();
            match &self.graph[edge_idx] {
                DependencyType::Direct(_) => {
                    graph_for_toposort.add_edge(u, v, ());
                }
                DependencyType::MemoryBlock(_) => {
                    // Ignore memory block dependencies for topological sort
                }
            }
        }

        match toposort(&graph_for_toposort, None) {
            Ok(order) => Ok(order),
            Err(e) => Err(FrameworkError::GraphError(format!(
                "Causal loop detected that cannot be resolved by memory blocks: {:?}",
                e.node_id()
            ))),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct FmuConfig {
    name: String,
    path: String,
    // Add other FMU specific configurations here
}

#[derive(Debug, Deserialize)]
pub struct GpioConfig {
    name: String,
    pins: Vec<u8>,
    // Add other GPIO specific configurations here
}

#[derive(Debug, Deserialize)]
pub struct SerialConfig {
    name: String,
    port: String,
    baud_rate: u32,
    /// The order of the signals in each frame that the task writes (REQ-HIL-LINK). A link without
    /// signals writes nothing.
    #[serde(default)]
    signals: Vec<String>,
    /// The order of the signals in each frame that the task reads (REQ-HIL-LINK). Empty means that
    /// the link reads the frames it writes, which is the case of a symmetric link.
    #[serde(default)]
    read_signals: Vec<String>,
    /// True for a link that answers instead of broadcasting: it writes a frame only in a step in
    /// which it received one (REQ-HIL-SOLICITED). A target with one byte of receive buffer needs
    /// this, because it cannot listen while it waits.
    #[serde(default)]
    solicited: bool,
    /// The time that one read waits for the next byte, in milliseconds. A solicited link wants a
    /// short one, so that the reply follows the request without the wait of a stream whose sender
    /// has nothing more to say.
    #[serde(default = "default_read_timeout_ms")]
    read_timeout_ms: u64,
}

/// The default time that one read waits for the next byte.
fn default_read_timeout_ms() -> u64 {
    5
}

#[derive(Debug, Deserialize)]
pub struct UdpConfig {
    name: String,
    local_addr: String,
    remote_addr: String,
    /// The order of the signals in each frame that the task writes (REQ-HIL-LINK). A link without
    /// signals writes nothing.
    #[serde(default)]
    signals: Vec<String>,
    /// The order of the signals in each frame that the task reads (REQ-HIL-LINK). Empty means that
    /// the link reads the frames it writes, which is the case of a symmetric link.
    #[serde(default)]
    read_signals: Vec<String>,
    /// True for a link that answers instead of broadcasting: it writes a frame only in a step in
    /// which it received one (REQ-HIL-SOLICITED). A peer that keeps its own clock and its own
    /// window needs this, so that the loop of the step does not run ahead of the frames.
    #[serde(default)]
    solicited: bool,
}

#[derive(Debug, Deserialize)]
pub struct AnalogConfig {
    name: String,
    channels: Vec<u8>,
    is_input: bool,
    sampling_rate_hz: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct ModbusTcpConfig {
    name: String,
    ip_address: String,
    port: u16,
}

#[derive(Debug, Deserialize)]
pub struct CustomConfig {
    name: String,
    // Add custom configuration fields here
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum TaskConfig {
    Fmu(FmuConfig),
    Gpio(GpioConfig),
    Serial(SerialConfig),
    Udp(UdpConfig),
    Analog(AnalogConfig),
    ModbusTcp(ModbusTcpConfig),
    Custom(CustomConfig),
    // Add other task types here
}

#[derive(Debug, Deserialize)]
pub struct DependencyConfig {
    from: String,
    to: String,
    #[serde(rename = "type")]
    dep_type: String, // "direct" or "memory_block"
    data_flow: String,
}

#[derive(Debug, Deserialize)]
pub struct LoggingConfig {
    pub log_file: String,
    pub log_interval_millis: Option<u64>,
    pub logged_outputs: HashMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct SimulationConfig {
    #[serde(default)]
    tasks: Vec<TaskConfig>,
    #[serde(default)]
    dependencies: Vec<DependencyConfig>,
    time_multiplier: Option<f64>,
    pub logging: Option<LoggingConfig>,
}

// Task creator functions
fn create_fmu_task(config: TaskConfig) -> Result<Box<dyn SimulationTask>, FrameworkError> {
    if let TaskConfig::Fmu(cfg) = config {
        Ok(Box::new(FmuTask::new(cfg.name, cfg.path)?))
    } else {
        Err(FrameworkError::ConfigurationError(
            "Invalid config for FMU task".to_string(),
        ))
    }
}

fn create_gpio_task(config: TaskConfig) -> Result<Box<dyn SimulationTask>, FrameworkError> {
    if let TaskConfig::Gpio(cfg) = config {
        Ok(Box::new(GpioTask::new(cfg.name, cfg.pins)))
    } else {
        Err(FrameworkError::ConfigurationError(
            "Invalid config for GPIO task".to_string(),
        ))
    }
}

fn create_serial_task(config: TaskConfig) -> Result<Box<dyn SimulationTask>, FrameworkError> {
    if let TaskConfig::Serial(cfg) = config {
        Ok(Box::new(
            SerialTask::with_read_signals(
                cfg.name,
                cfg.port,
                cfg.baud_rate,
                cfg.signals,
                cfg.read_signals,
            )
            .solicited(cfg.solicited)
            .read_timeout_ms(cfg.read_timeout_ms),
        ))
    } else {
        Err(FrameworkError::ConfigurationError(
            "Invalid config for Serial task".to_string(),
        ))
    }
}

fn create_udp_task(config: TaskConfig) -> Result<Box<dyn SimulationTask>, FrameworkError> {
    if let TaskConfig::Udp(cfg) = config {
        Ok(Box::new(
            UdpTask::with_read_signals(
                cfg.name,
                cfg.local_addr,
                cfg.remote_addr,
                cfg.signals,
                cfg.read_signals,
            )
            .solicited(cfg.solicited),
        ))
    } else {
        Err(FrameworkError::ConfigurationError(
            "Invalid config for UDP task".to_string(),
        ))
    }
}

fn create_analog_task(config: TaskConfig) -> Result<Box<dyn SimulationTask>, FrameworkError> {
    if let TaskConfig::Analog(cfg) = config {
        Ok(Box::new(AnalogTask::new(
            cfg.name,
            cfg.channels,
            cfg.is_input,
            cfg.sampling_rate_hz,
        )))
    } else {
        Err(FrameworkError::ConfigurationError(
            "Invalid config for Analog task".to_string(),
        ))
    }
}

fn create_modbus_tcp_task(config: TaskConfig) -> Result<Box<dyn SimulationTask>, FrameworkError> {
    if let TaskConfig::ModbusTcp(cfg) = config {
        Ok(Box::new(ModbusTcpTask::new(
            cfg.name,
            cfg.ip_address,
            cfg.port,
        )))
    } else {
        Err(FrameworkError::ConfigurationError(
            "Invalid config for Modbus TCP task".to_string(),
        ))
    }
}

fn create_custom_task(config: TaskConfig) -> Result<Box<dyn SimulationTask>, FrameworkError> {
    if let TaskConfig::Custom(cfg) = config {
        Ok(Box::new(CustomTask::new(cfg.name)))
    } else {
        Err(FrameworkError::ConfigurationError(
            "Invalid config for Custom task".to_string(),
        ))
    }
}

pub struct Logger {
    writer: Writer<File>,
    headers_written: bool,
    logged_output_names: Vec<String>,
}

impl Logger {
    pub fn new(file_path: &str, logged_output_names: Vec<String>) -> Result<Self, FrameworkError> {
        let file = File::create(file_path).map_err(FrameworkError::IoError)?;
        let writer = Writer::from_writer(file);
        Ok(Logger {
            writer,
            headers_written: false,
            logged_output_names,
        })
    }

    pub fn write_headers(&mut self) -> Result<(), FrameworkError> {
        let mut headers = vec!["Time".to_string()];
        headers.extend(self.logged_output_names.iter().cloned());
        self.writer
            .write_record(headers)
            .map_err(FrameworkError::CsvError)?;
        self.headers_written = true;
        Ok(())
    }

    pub fn write_record(
        &mut self,
        current_time_secs: f64,
        task_outputs: &HashMap<String, HashMap<String, f64>>,
    ) -> Result<(), FrameworkError> {
        if !self.headers_written {
            eprintln!("Warning: Attempted to write data before headers.");
        }
        let mut record = vec![format!("{}", current_time_secs)];
        for output_name in &self.logged_output_names {
            let parts: Vec<&str> = output_name.split(".").collect();
            if parts.len() == 2 {
                let task_name = parts[0];
                let output_var_name = parts[1];
                if let Some(task_output_map) = task_outputs.get(task_name) {
                    if let Some(value) = task_output_map.get(output_var_name) {
                        record.push(format!("{}", value));
                    } else {
                        record.push("".to_string()); // Placeholder for missing value
                    }
                } else {
                    record.push("".to_string()); // Placeholder for missing task
                }
            } else {
                record.push("".to_string()); // Invalid format
            }
        }
        self.writer
            .write_record(record)
            .map_err(FrameworkError::CsvError)?;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), FrameworkError> {
        self.writer.flush().map_err(FrameworkError::IoError)?;
        Ok(())
    }
}

pub async fn send_control_command(command: SimulationStatus) -> Result<(), FrameworkError> {
    let client = reqwest::Client::new();
    let url = match command {
        SimulationStatus::Running => "http://127.0.0.1:3030/control?cmd=start",
        SimulationStatus::Paused => "http://127.0.0.1:3030/control?cmd=pause",
        SimulationStatus::Stopped => "http://127.0.0.1:3030/control?cmd=stop",
    };

    client
        .get(url)
        .send()
        .await
        .map_err(|e| FrameworkError::WebServerError(e.to_string()))?;

    Ok(())
}

pub async fn start_web_server(
    sim_graph_arc: Arc<RwLock<SimulationGraph>>,
    mut shutdown_rx: watch::Receiver<SimulationStatus>,
) -> Result<
    (
        watch::Sender<SimulationStatus>,
        Arc<RwLock<SimulationData>>,
        tokio::task::JoinHandle<Result<(), FrameworkError>>,
        watch::Sender<SimulationStatus>,
    ),
    FrameworkError,
> {
    println!("start_web_server: Initializing...");
    let (status_tx, _status_rx) = watch::channel(SimulationStatus::Stopped);
    let simulation_data = Arc::new(RwLock::new(SimulationData {
        current_time_secs: 0.0,
        task_outputs: HashMap::new(),
        task_execution_times_micros: HashMap::new(),
        timing: TimingStats::default(),
    }));

    let data_filter_for_web = Arc::clone(&simulation_data);
    let data_filter = warp::any().map(move || data_filter_for_web.clone());

    let status_tx_for_routes = status_tx.clone();

    let _sim_graph_for_web_data = Arc::clone(&sim_graph_arc);
    let sim_graph_for_web_graph = Arc::clone(&sim_graph_arc);
    let sim_graph_for_web_params = Arc::clone(&sim_graph_arc);
    let sim_graph_for_web_set_params = Arc::clone(&sim_graph_arc);

    let combined_routes = warp::path!("hello")
        .map(|| "Hello, world!")
        .or(warp::path("control")
            .and(warp::query::<HashMap<String, String>>())
            .map(move |params: HashMap<String, String>| {
                if let Some(cmd) = params.get("cmd") {
                    match cmd.as_str() {
                        "start" => {
                            println!("Web server: Received start command.");
                            let _ = status_tx_for_routes.send(SimulationStatus::Running);
                            "Simulation started."
                        }
                        "pause" => {
                            println!("Web server: Received pause command.");
                            let _ = status_tx_for_routes.send(SimulationStatus::Paused);
                            "Simulation paused."
                        }
                        "resume" => {
                            println!("Web server: Received resume command.");
                            let _ = status_tx_for_routes.send(SimulationStatus::Running);
                            "Simulation resumed."
                        }
                        "stop" => {
                            println!("Web server: Received stop command.");
                            let _ = status_tx_for_routes.send(SimulationStatus::Stopped);
                            "Simulation stopped."
                        }
                        _ => "Unknown command.",
                    }
                } else {
                    "No command specified."
                }
            }))
        .or(warp::path!("data").and(data_filter.clone()).and_then(
            move |data: Arc<RwLock<SimulationData>>| async move {
                println!("Web server: Data endpoint hit.");
                let data = data.read().await;
                Ok::<_, warp::Rejection>(warp::reply::json(&*data))
            },
        ))
        .or(warp::path!("graph").and(warp::any()).and_then(move || {
            println!("Web server: Graph endpoint hit.");
            let sim_graph_for_web = Arc::clone(&sim_graph_for_web_graph);
            async move {
                let sim_graph_guard = sim_graph_for_web.read().await;
                let mut tasks_info = Vec::new();
                for node_index in sim_graph_guard.graph.node_indices() {
                    let task_arc = sim_graph_guard.graph[node_index].clone();
                    let task = task_arc.read().await;
                    tasks_info.push(WebTaskInfo {
                        name: task.get_name(),
                        inputs: task.get_inputs(),
                        outputs: task.get_outputs(),
                    });
                }

                let mut dependencies_info = Vec::new();
                for edge_index in sim_graph_guard.graph.edge_indices() {
                    let (from_node, to_node) =
                        sim_graph_guard.graph.edge_endpoints(edge_index).unwrap();
                    let from_task_name = sim_graph_guard.graph[from_node].read().await.get_name();
                    let to_task_name = sim_graph_guard.graph[to_node].read().await.get_name();
                    let dep_type = match &sim_graph_guard.graph[edge_index] {
                        DependencyType::Direct(data_flow) => WebDependencyInfo {
                            from_task: from_task_name,
                            to_task: to_task_name,
                            data_flow: data_flow.clone(),
                            dep_type: "direct".to_string(),
                        },
                        DependencyType::MemoryBlock(data_flow) => WebDependencyInfo {
                            from_task: from_task_name,
                            to_task: to_task_name,
                            data_flow: data_flow.clone(),
                            dep_type: "memory_block".to_string(),
                        },
                    };
                    dependencies_info.push(dep_type);
                }

                let graph_info = WebGraphInfo {
                    tasks: tasks_info,
                    dependencies: dependencies_info,
                };
                Ok::<_, warp::Rejection>(warp::reply::json(&graph_info))
            }
        }))
        .or(warp::path!("parameters")
            .and(warp::any())
            .and_then(move || {
                println!("Web server: Parameters endpoint hit.");
                let sim_graph_for_web = Arc::clone(&sim_graph_for_web_params);
                async move {
                    let sim_graph_guard = sim_graph_for_web.read().await;
                    let mut all_parameters: HashMap<String, HashMap<String, Parameter>> =
                        HashMap::new();
                    for node_index in sim_graph_guard.graph.node_indices() {
                        let task_arc = sim_graph_guard.graph[node_index].clone();
                        let task = task_arc.read().await;
                        let parameters = task.get_parameters();
                        if !parameters.is_empty() {
                            all_parameters.insert(task.get_name(), parameters);
                        }
                    }
                    Ok::<_, warp::Rejection>(warp::reply::json(&all_parameters))
                }
            }))
        .or(warp::path!("parameters" / "set")
            .and(warp::post())
            .and(warp::body::json())
            .and(warp::any())
            .and_then(move |req: SetParameterRequest| {
                println!("Web server: Set parameters endpoint hit.");
                let sim_graph_for_web = Arc::clone(&sim_graph_for_web_set_params);
                async move {
                    let sim_graph_guard = sim_graph_for_web.write().await;
                    for node_index in sim_graph_guard.graph.node_indices() {
                        let task_arc = sim_graph_guard.graph[node_index].clone();
                        let mut task = task_arc.write().await;
                        if task.get_name() == req.task_name {
                            match task.set_parameter(&req.param_name, req.param_value) {
                                Ok(_) => {
                                    return Ok::<_, warp::Rejection>(warp::reply::json(
                                        &"Parameter set successfully.",
                                    ))
                                }
                                Err(e) => return Err(warp::reject::custom(e)),
                            }
                        }
                    }
                    Err(warp::reject::custom(FrameworkError::ConfigurationError(
                        format!("Task '{}' not found.", req.task_name),
                    )))
                }
            }));

    let server_handle = tokio::spawn(async move {
        let addr = ([127, 0, 0, 1], 3030);
        println!("Web server bound to address: {:?}", addr);
        let (_, server) =
            warp::serve(combined_routes).bind_with_graceful_shutdown(addr, async move {
                shutdown_rx.changed().await.ok();
                println!("Web server shutting down.");
            });
        server.await;
        println!("Web server task finished gracefully.");
        Ok::<(), FrameworkError>(())
    });

    println!("Web server running on http://127.0.0.1:3030/hello");
    println!("start_web_server: Initialization complete.");

    Ok((status_tx.clone(), simulation_data, server_handle, status_tx))
}

pub async fn run_framework(
    simulation_duration_secs_cli: u64,
    time_step_millis_cli: u64,
    config_file_path: Option<PathBuf>,
    mut status_rx: watch::Receiver<SimulationStatus>,
    simulation_data: Arc<RwLock<SimulationData>>,
    sim_graph_arc: Arc<RwLock<SimulationGraph>>,
) -> Result<(), FrameworkError> {
    println!("run_framework: Starting...");

    let config: SimulationConfig = {
        let path = config_file_path.ok_or(FrameworkError::ConfigurationError(
            "Configuration file path not provided.".to_string(),
        ))?;
        println!("run_framework: Reading config from {}", path.display());
        let config_content = fs::read_to_string(&path).await?;

        let deserialized_config: SimulationConfig = toml::from_str(&config_content)?;
        deserialized_config
    };

    let simulation_duration = Duration::from_secs(simulation_duration_secs_cli);
    let mut time_step = Duration::from_millis(time_step_millis_cli);

    // Apply time multiplier from config if present
    if let Some(multiplier) = config.time_multiplier {
        if multiplier > 0.0 {
            time_step = Duration::from_secs_f64(time_step.as_secs_f64() / multiplier);
            println!(
                "run_framework: Applying time multiplier: {}. Adjusted time step: {:?}",
                multiplier, time_step
            );
        }
    }

    let mut ticks: u64 = 0;
    let mut timing = TimingStats::default();
    let mut current_time = Duration::from_secs(0);

    println!("run_framework: Starting simulation loop...");

    let mut sim_graph = SimulationGraph::new();
    let mut task_factory = TaskFactory::new();
    let mut io_task_indices: Vec<NodeIndex> = Vec::new();

    // Register task creators
    task_factory.register_task("Fmu", create_fmu_task);
    task_factory.register_task("Gpio", create_gpio_task);
    task_factory.register_task("Serial", create_serial_task);
    task_factory.register_task("Udp", create_udp_task);
    task_factory.register_task("Analog", create_analog_task);
    task_factory.register_task("ModbusTcp", create_modbus_tcp_task);
    task_factory.register_task("Custom", create_custom_task);

    // Populate sim_graph from config
    for task_config in config.tasks {
        println!("run_framework: Creating task: {:?}", task_config);
        let task = task_factory.create_task(task_config)?;
        let task_name = task.get_name();
        let is_io = task.as_any().is::<GpioTask>()
            || task.as_any().is::<SerialTask>()
            || task.as_any().is::<UdpTask>()
            || task.as_any().is::<AnalogTask>()
            || task.as_any().is::<ModbusTcpTask>();
        let task_arc = Arc::new(RwLock::new(task));
        let node_index = sim_graph.add_task(task_name, task_arc.clone());
        if is_io {
            io_task_indices.push(node_index);
        }
    }

    for dep_config in config.dependencies {
        println!("run_framework: Adding dependency: {:?}", dep_config);
        let dep_type = match dep_config.dep_type.as_str() {
            "direct" => DependencyType::Direct(dep_config.data_flow),
            "memory_block" => DependencyType::MemoryBlock(dep_config.data_flow),
            _ => {
                return Err(FrameworkError::ConfigurationError(format!(
                    "Unknown dependency type: {}",
                    dep_config.dep_type
                )))
            }
        };
        sim_graph.add_dependency(&dep_config.from, &dep_config.to, dep_type)?;
    }

    let execution_order = sim_graph.get_execution_order()?;
    println!("run_framework: Execution order determined.");

    *sim_graph_arc.write().await = sim_graph; // Update the shared sim_graph_arc

    // Initialize I/O tasks
    for node_index in &io_task_indices {
        let task_arc = sim_graph_arc.read().await.graph[*node_index].clone();
        let mut task = task_arc.write().await;
        println!(
            "run_framework: Initializing I/O for task: {}",
            task.get_name()
        );
        if let Some(io_task) = task.as_any_mut().downcast_mut::<GpioTask>() {
            if let Err(e) = io_task.initialize_io().await {
                eprintln!("Error initializing GPIO task {}: {}", io_task.get_name(), e);
                return Err(e);
            }
        } else if let Some(io_task) = task.as_any_mut().downcast_mut::<SerialTask>() {
            if let Err(e) = io_task.initialize_io().await {
                eprintln!(
                    "Error initializing Serial task {}: {}",
                    io_task.get_name(),
                    e
                );
                return Err(e);
            }
        } else if let Some(io_task) = task.as_any_mut().downcast_mut::<UdpTask>() {
            if let Err(e) = io_task.initialize_io().await {
                eprintln!("Error initializing UDP task {}: {}", io_task.get_name(), e);
                return Err(e);
            }
        } else if let Some(io_task) = task.as_any_mut().downcast_mut::<AnalogTask>() {
            if let Err(e) = io_task.initialize_io().await {
                eprintln!(
                    "Error initializing Analog task {}: {}",
                    io_task.get_name(),
                    e
                );
                return Err(e);
            }
        } else if let Some(io_task) = task.as_any_mut().downcast_mut::<ModbusTcpTask>() {
            if let Err(e) = io_task.initialize_io().await {
                eprintln!(
                    "Error initializing Modbus TCP task {}: {}",
                    io_task.get_name(),
                    e
                );
                return Err(e);
            }
        }
    }

    let mut logger = if let Some(logging_config) = &config.logging {
        println!(
            "run_framework: Initializing logger with config: {:?}",
            logging_config
        );
        let mut logged_output_names = Vec::new();
        for (task_name, outputs) in &logging_config.logged_outputs {
            for output_name in outputs {
                logged_output_names.push(format!("{}.{}", task_name, output_name));
            }
        }
        Logger::new(&logging_config.log_file, logged_output_names)?
    } else {
        println!("run_framework: Initializing default logger.");
        Logger::new("simulation_log.csv", vec!["FMU1.output_var".to_string()])?
    };

    // Write CSV headers
    logger.write_headers()?;
    println!("run_framework: CSV headers written.");

    // REQ-DETERMINISTIC-EXECUTION: Ensuring deterministic execution is crucial for real-time simulations.
    // This involves careful consideration of:
    // - Floating-point arithmetic: Use fixed-point or ensure consistent FPU settings across platforms.
    // - Random number generation: Use deterministic PRNGs with fixed seeds.
    // - Thread scheduling: Rely on RTOS features (e.g., Linux RT patch) for predictable task execution.
    // - External interactions: Minimize non-deterministic I/O or provide mechanisms to make it deterministic.

    // REQ-ERROR-HANDLING: Robust error handling is critical for real-time systems.
    // The framework aims to provide informative error messages and graceful exits
    // upon critical failures during configuration, graph construction, or I/O operations.
    // Future enhancements may include more sophisticated error recovery mechanisms.

    // The clock of the loop starts here, after the configuration and the devices are ready: a long
    // start would otherwise leave every cycle of the run late by the time the start took.
    //
    // A late cycle lets the next one start at once, so a short overrun is caught up and the plant
    // keeps real time; an overrun that the loop cannot catch up with shows as a growing lateness,
    // which is the honest reading of a loop that cannot hold its step (REQ-TIMING-ACCOUNTING).
    let base = std::time::Instant::now();
    let mut interval = time::interval_at(time::Instant::now() + time_step, time_step);
    interval.set_missed_tick_behavior(time::MissedTickBehavior::Burst);

    loop {
        tokio::select! {
            _ = interval.tick() => {
                // Handle tick
            }
            res = status_rx.changed() => {
                println!("run_framework: Status change detected.");
                if res.is_err() {
                    println!("run_framework: Status sender dropped, exiting loop.");
                    break;
                }
                // Status changed, re-evaluate in next iteration
            }
        }

        let current_status = status_rx.borrow().clone();
        logln!("run_framework: Current status: {:?}", current_status);

        match current_status {
            SimulationStatus::Running => {
                ticks += 1;
                let expected = base + time_step * (ticks as u32);
                let late = std::time::Instant::now().saturating_duration_since(expected);
                current_time += time_step;
                logln!("run_framework: Simulation Time: {:?}", current_time);

                // Read all I/O inputs
                for node_index in &io_task_indices {
                    let task_arc = sim_graph_arc.read().await.graph[*node_index].clone();
                    let mut task = task_arc.write().await;
                    logln!("run_framework: Reading I/O for task: {}", task.get_name());
                    if let Some(io_task) = task.as_any_mut().downcast_mut::<GpioTask>() {
                        if let Err(e) = io_task.read_io().await {
                            eprintln!("Error reading from GPIO task {}: {}", io_task.get_name(), e);
                        }
                    }
                    if let Some(io_task) = task.as_any_mut().downcast_mut::<SerialTask>() {
                        if let Err(e) = io_task.read_io().await {
                            eprintln!(
                                "Error reading from Serial task {}: {}",
                                io_task.get_name(),
                                e
                            );
                        }
                    }
                    if let Some(io_task) = task.as_any_mut().downcast_mut::<UdpTask>() {
                        if let Err(e) = io_task.read_io().await {
                            eprintln!("Error reading from UDP task {}: {}", io_task.get_name(), e);
                        }
                    }
                    if let Some(io_task) = task.as_any_mut().downcast_mut::<AnalogTask>() {
                        if let Err(e) = io_task.read_io().await {
                            eprintln!(
                                "Error reading from Analog task {}: {}",
                                io_task.get_name(),
                                e
                            );
                        }
                    }
                    if let Some(io_task) = task.as_any_mut().downcast_mut::<ModbusTcpTask>() {
                        if let Err(e) = io_task.read_io().await {
                            eprintln!(
                                "Error reading from Modbus TCP task {}: {}",
                                io_task.get_name(),
                                e
                            );
                        }
                    }
                }

                // Update shared simulation data
                let mut sim_data_guard = simulation_data.write().await;
                sim_data_guard.current_time_secs = current_time.as_secs_f64();
                sim_data_guard.task_outputs.clear();
                sim_data_guard.task_execution_times_micros.clear();

                for node_index in &execution_order {
                    let task_arc = sim_graph_arc.read().await.graph[*node_index].clone();
                    let mut task = task_arc.write().await;
                    let task_name = task.get_name();

                    let start_time = time::Instant::now();
                    logln!("run_framework: Executing task: {}", task_name);
                    if let Err(e) = task.execute(current_time).await {
                        eprintln!("Error executing task {}: {}", task.get_name(), e);
                        // Here we could implement different recovery mechanisms:
                        // 1. Skip this task for the current step.
                        // 2. Attempt to re-initialize the task.
                        // 3. Stop the simulation gracefully.
                        // For now, we'll just log and continue, but a more robust solution
                        // would involve a configurable error strategy.
                    }
                    let end_time = time::Instant::now();
                    let elapsed_micros = (end_time - start_time).as_micros() as u64;

                    // Store execution time
                    sim_data_guard
                        .task_execution_times_micros
                        .insert(task.get_name(), elapsed_micros);

                    // Collect outputs for monitoring
                    let mut task_output_map = HashMap::new();
                    for output_name in task.get_outputs() {
                        if let Some(output_val) = task.get_output_value(&output_name) {
                            task_output_map.insert(output_name, output_val);
                        }
                    }
                    // Hand the outputs of this task to the tasks that depend on it, so a chain
                    // carries a signal from the plant to the link and back (REQ-DATA-FLOW). The
                    // source is released first, so a long chain cannot deadlock against itself.
                    let edges = sim_graph_arc.read().await.successors(*node_index);
                    drop(task);
                    for (target, dependency) in edges {
                        // A memory block models the one step of delay that a link needs to close a
                        // loop: the value still moves, one cycle later (REQ-DATA-FLOW).
                        let flow = match dependency {
                            DependencyType::Direct(flow) | DependencyType::MemoryBlock(flow) => {
                                flow
                            }
                        };
                        if flow != "output_to_input" || target == *node_index {
                            continue;
                        }
                        let target_arc = sim_graph_arc.read().await.graph[target].clone();
                        let mut target_task = target_arc.write().await;
                        for (name, value) in &task_output_map {
                            target_task.set_input(name, *value);
                        }
                    }

                    if !task_output_map.is_empty() {
                        sim_data_guard
                            .task_outputs
                            .insert(task_name, task_output_map);
                    }

                    // Log FMU1 output_var
                    if let Err(e) = logger
                        .write_record(current_time.as_secs_f64(), &sim_data_guard.task_outputs)
                    {
                        eprintln!("Failed to write log record: {}", e);
                    }
                }
                drop(sim_data_guard); // Release the write lock

                // Write all I/O outputs
                for node_index in &io_task_indices {
                    let task_arc = sim_graph_arc.read().await.graph[*node_index].clone();
                    let mut task = task_arc.write().await;
                    logln!("run_framework: Writing I/O for task: {}", task.get_name());
                    if let Some(io_task) = task.as_any_mut().downcast_mut::<GpioTask>() {
                        if let Err(e) = io_task.write_io().await {
                            eprintln!("Error writing to GPIO task {}: {}", io_task.get_name(), e);
                        }
                    }
                    if let Some(io_task) = task.as_any_mut().downcast_mut::<SerialTask>() {
                        if let Err(e) = io_task.write_io().await {
                            eprintln!("Error writing to Serial task {}: {}", io_task.get_name(), e);
                        }
                    }
                    if let Some(io_task) = task.as_any_mut().downcast_mut::<UdpTask>() {
                        if let Err(e) = io_task.write_io().await {
                            eprintln!("Error writing to UDP task {}: {}", io_task.get_name(), e);
                        }
                    }
                    if let Some(io_task) = task.as_any_mut().downcast_mut::<AnalogTask>() {
                        if let Err(e) = io_task.write_io().await {
                            eprintln!("Error writing to Analog task {}: {}", io_task.get_name(), e);
                        }
                    }
                    if let Some(io_task) = task.as_any_mut().downcast_mut::<ModbusTcpTask>() {
                        if let Err(e) = io_task.write_io().await {
                            eprintln!(
                                "Error writing to Modbus TCP task {}: {}",
                                io_task.get_name(),
                                e
                            );
                        }
                    }
                }

                let busy = std::time::Instant::now().saturating_duration_since(expected + late);
                timing.record(late, busy, time_step);
                simulation_data.write().await.timing = timing.clone();

                if current_time >= simulation_duration {
                    println!("run_framework: Simulation finished.");
                    break;
                }
            }
            SimulationStatus::Paused => {
                println!(
                    "run_framework: Simulation Paused at Time: {:?}",
                    current_time
                );
                // Do nothing, just wait for status change
            }
            SimulationStatus::Stopped => {
                println!("run_framework: Simulation Stopped.");
                break;
            }
        }
    }

    logger.flush()?;
    println!("run_framework: Logger flushed.");
    println!("run_framework: Timing: {}", timing.report());

    Ok(())
}

#[cfg(test)]
mod serial_write_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    /// A wire that takes a byte string only in pieces, the way a pseudo-terminal with a full
    /// buffer does: it says `WouldBlock` until the application on the other side reads.
    struct ReluctantLink {
        room: Arc<AtomicUsize>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl std::io::Read for ReluctantLink {
        fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
        }
    }

    impl std::io::Write for ReluctantLink {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            let room = self.room.load(std::sync::atomic::Ordering::SeqCst);
            if room == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock));
            }
            let count = buffer.len().min(room);
            self.written
                .lock()
                .unwrap()
                .extend_from_slice(&buffer[..count]);
            self.room
                .fetch_sub(count, std::sync::atomic::Ordering::SeqCst);
            Ok(count)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A link that refuses a write leaves the frame whole in the queue of the task, and finishes it
    /// in the steps that follow: the bytes on the wire are always one frame, never a prefix of one.
    #[tokio::test]
    async fn a_busy_wire_delays_a_frame_instead_of_cutting_it() {
        let room = Arc::new(AtomicUsize::new(0));
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut task = SerialTask::with_signals(
            "Link".to_string(),
            "a wire".to_string(),
            115200,
            vec!["altitude".to_string()],
        );
        task.solicited = true;
        task.heard = true;
        task.inputs.insert("altitude".to_string(), 1000.4);
        task.link = Some(Mutex::new(Box::new(ReluctantLink {
            room: Arc::clone(&room),
            written: Arc::clone(&written),
        })));

        // The wire is full: the step ends, the frame waits, and nothing is cut.
        task.write_io()
            .await
            .expect("a refused write is not an error");
        let length = frame_len(1);
        assert_eq!(task.pending.len(), length, "the frame waits whole");
        assert_eq!(written.lock().unwrap().len(), 0, "no byte went out");
        assert_eq!(task.tx_frames, 0);

        // Eight bytes of room: the head goes out, the rest waits.
        room.store(8, std::sync::atomic::Ordering::SeqCst);
        task.write_io()
            .await
            .expect("a partial write is not an error");
        assert_eq!(task.pending.len(), length - 8);
        assert_eq!(written.lock().unwrap().len(), 8);

        // Room for the rest: the frame is complete, and it is the frame that was built first.
        room.store(1024, std::sync::atomic::Ordering::SeqCst);
        task.write_io().await.expect("the wire has room");
        assert!(task.pending.is_empty());
        assert_eq!(task.tx_frames, 1);
        assert!(
            !task.heard,
            "the answer went out, so the next request is new"
        );

        let bytes = written.lock().unwrap().clone();
        assert_eq!(bytes.len(), length);
        let frame = Frame::decode(&bytes).expect("one whole frame, in one piece");
        assert_eq!(frame.values[0], 1000.4);
    }
}

#[cfg(test)]
mod udp_link_tests {
    use super::*;

    /// A peer of the link: the other end of the datagrams, on a port of its own.
    async fn peer() -> tokio::net::UdpSocket {
        tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("a peer binds a port")
    }

    /// A link that names both directions, bound to a port of its own.
    async fn link(peer: &tokio::net::UdpSocket, solicited: bool) -> UdpTask {
        let remote = peer.local_addr().expect("the peer has an address");
        let mut task = UdpTask::with_read_signals(
            "Link".to_string(),
            "127.0.0.1:0".to_string(),
            remote.to_string(),
            vec!["altitude_ft".to_string(), "ias_kt".to_string()],
            vec!["elevator_deg".to_string(), "throttle".to_string()],
        )
        .solicited(solicited);
        task.initialize_io().await.expect("the link binds");
        task.inputs.insert("altitude_ft".to_string(), 1_000.4);
        task.inputs.insert("ias_kt".to_string(), 120.5);
        task
    }

    fn somewhere(task: &UdpTask) -> std::net::SocketAddr {
        task.socket
            .as_ref()
            .expect("the link is bound")
            .local_addr()
            .expect("the link has an address")
    }

    /// Reads the steps of the loop until the link is in the state that the test waits for. A step
    /// of the loop reads once, so a datagram that is still on its way is picked up by the next one
    /// — which is exactly the behaviour of a link that runs beside a plant, and not a race to hide.
    async fn read_until(task: &mut UdpTask, done: impl Fn(&UdpTask) -> bool) {
        for _ in 0..200 {
            task.read_io().await.expect("the link reads");
            if done(task) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the link never reached the expected state");
    }

    /// One datagram is one whole frame, in both directions: the peer decodes what the plant sent,
    /// and its answer lands in the outputs of the task.
    #[tokio::test]
    async fn a_udp_frame_crosses_both_ways() {
        let peer = peer().await;
        let mut task = link(&peer, false).await;

        task.write_io().await.expect("the link writes");
        assert_eq!(task.tx_frames, 1);

        let mut buffer = [0u8; 256];
        let (count, _) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            peer.recv_from(&mut buffer),
        )
        .await
        .expect("the frame arrives")
        .expect("the peer reads");
        let frame = Frame::decode(&buffer[..count]).expect("one whole frame, in one piece");
        assert_eq!(frame.values, vec![1_000.4f32, 120.5f32]);

        let answer = Frame {
            seq: 41,
            t_us: 7,
            kind: KIND_STATE,
            flags: 0,
            values: vec![3.5, -1.25],
        }
        .encode()
        .expect("the answer encodes");
        peer.send_to(&answer, somewhere(&task))
            .await
            .expect("the peer answers");

        read_until(&mut task, |task| {
            task.get_output_value("elevator_deg") == Some(3.5)
        })
        .await;
        assert_eq!(task.get_output_value("throttle"), Some(-1.25));
        assert_eq!(task.get_output_value("rx_frames"), Some(1.0));
        assert_eq!(task.get_output_value("rx_errors"), Some(0.0));
    }

    /// A solicited link is silent until it hears the peer, and answers once per frame it heard:
    /// the loop of a peer that keeps its own window does not run ahead of the frames.
    #[tokio::test]
    async fn a_solicited_link_stays_quiet_until_a_frame_arrives() {
        let peer = peer().await;
        let mut task = link(&peer, true).await;

        task.write_io()
            .await
            .expect("the silent step is not an error");
        assert_eq!(task.tx_frames, 0, "nothing was heard, so nothing went out");
        let mut buffer = [0u8; 256];
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                peer.recv_from(&mut buffer)
            )
            .await
            .is_err(),
            "the peer heard nothing"
        );

        let request = Frame {
            seq: 1,
            t_us: 0,
            kind: KIND_STATE,
            flags: 0,
            values: vec![2.5, 0.4],
        }
        .encode()
        .expect("the request encodes");
        peer.send_to(&request, somewhere(&task))
            .await
            .expect("the peer asks");
        read_until(&mut task, |task| task.heard).await;

        task.write_io().await.expect("the link answers");
        assert_eq!(task.tx_frames, 1);

        task.write_io().await.expect("the second step is silent");
        assert_eq!(task.tx_frames, 1, "one answer for one request");
    }

    /// A datagram that does not decode is a fault of the network, and it is counted rather than
    /// trusted: the outputs keep the last good frame.
    #[tokio::test]
    async fn a_corrupt_datagram_is_counted_and_ignored() {
        let peer = peer().await;
        let mut task = link(&peer, false).await;

        let good = Frame {
            seq: 1,
            t_us: 0,
            kind: KIND_STATE,
            flags: 0,
            values: vec![4.0, 0.25],
        }
        .encode()
        .expect("the frame encodes");
        let mut bad = good.clone();
        bad[20] ^= 0xFF;

        peer.send_to(&good, somewhere(&task))
            .await
            .expect("the peer sends");
        peer.send_to(&bad, somewhere(&task))
            .await
            .expect("the peer sends");

        read_until(&mut task, |task| {
            task.get_output_value("rx_frames") == Some(1.0)
        })
        .await;
        for _ in 0..200 {
            if task.get_output_value("rx_errors").unwrap_or(0.0) >= 1.0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            task.read_io().await.expect("the link reads");
        }
        assert_eq!(task.get_output_value("elevator_deg"), Some(4.0));
        assert!(
            task.get_output_value("rx_errors").unwrap_or(0.0) >= 1.0,
            "the bad datagram is counted"
        );
    }
}
