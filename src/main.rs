use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
struct Cli {
    #[clap(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the simulation
    Run {
        /// Total duration of the simulation in seconds.
        #[clap(short, long, default_value_t = 10)]
        simulation_duration_secs: u64,

        /// Simulation time step in milliseconds.
        #[clap(short, long, default_value_t = 100)]
        time_step_millis: u64,

        /// Path to the simulation configuration TOML file.
        #[clap(short, long, value_name = "FILE")]
        config_file: Option<PathBuf>,

        /// Print nothing per step. A cycle of 10 ms cannot afford ten lines of log, and the log
        /// itself would cause the lateness that the run measures (REQ-QUIET-LOOP).
        #[clap(short, long)]
        quiet: bool,

        /// Ask the kernel for real-time service: lock the memory of the process and, when the
        /// process may, run the loop under the real-time scheduler (REQ-RT-SERVICE).
        #[clap(long)]
        rt: bool,
    },
    /// Control the simulation status (start, pause, resume, stop)
    Control {
        #[clap(subcommand)]
        command: ControlCommands,
    },
    /// Manage simulation scenarios
    Scenario {
        #[clap(subcommand)]
        command: ScenarioCommands,
    },
}

#[derive(Subcommand, Debug)]
enum ScenarioCommands {
    /// Save the current configuration as a scenario
    Save {
        /// The name of the scenario to save.
        #[clap(value_name = "NAME")]
        name: String,
        /// Path to the configuration file to save.
        #[clap(short, long, value_name = "FILE")]
        config_file: PathBuf,
    },
    /// Load a scenario and run the simulation
    Load {
        /// The name of the scenario to load.
        #[clap(value_name = "NAME")]
        name: String,
        /// Total duration of the simulation in seconds.
        #[clap(short, long, default_value_t = 10)]
        simulation_duration_secs: u64,

        /// Simulation time step in milliseconds.
        #[clap(short, long, default_value_t = 100)]
        time_step_millis: u64,
    },
    /// List all available scenarios
    List,
}

#[derive(Subcommand, Debug)]
enum ControlCommands {
    /// Start the simulation
    Start,
    /// Pause the simulation
    Pause,
    /// Resume the simulation
    Resume,
    /// Stop the simulation
    Stop,
}

/// Asks the kernel for the service that a real-time loop needs (REQ-RT-SERVICE).
///
/// Two things make the difference between a loop that mostly keeps its step and one that keeps it:
/// memory that is never paged out, and a scheduling policy that preempts ordinary work. Both need
/// privilege; an unprivileged run continues with a warning, which is what a laptop gives.
fn ask_for_real_time() {
    // SAFETY: `mlockall` takes no pointer and no length; it either locks the whole address space of
    // the process or fails with an error that the code reports.
    let locked = unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) };
    if locked == 0 {
        println!("r-sim: memory locked, the process cannot be paged out.");
    } else {
        let error = std::io::Error::last_os_error();
        println!(
            "r-sim: cannot lock memory ({error}); use a raised RLIMIT_MEMLOCK or CAP_IPC_LOCK."
        );
    }

    // SAFETY: `sched_setscheduler` with the current thread id and a zeroed parameter block that
    // carries only the priority; the kernel either accepts the policy or refuses it.
    let mut parameter: libc::sched_param = unsafe { std::mem::zeroed() };
    parameter.sched_priority = 50;
    let thread = unsafe { libc::pthread_self() };
    let set = unsafe { libc::pthread_setschedparam(thread, libc::SCHED_FIFO, &parameter) };
    if set == 0 {
        println!("r-sim: the loop runs under SCHED_FIFO at priority 50.");
    } else {
        let error = std::io::Error::last_os_error();
        println!(
            "r-sim: cannot take SCHED_FIFO ({error}); run under `chrt -f 50` or with CAP_SYS_NICE."
        );
    }
}

async fn run_simulation_logic(
    simulation_duration_secs: u64,
    time_step_millis: u64,
    config_file: Option<PathBuf>,
    quiet: bool,
    rt: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    framework::set_quiet(quiet);
    if rt {
        ask_for_real_time();
    }
    println!("r-sim: Real-Time Co-Simulation Framework");
    println!("Simulation Duration: {}s", simulation_duration_secs);
    println!("Time Step: {}ms", time_step_millis);
    if let Some(config_path) = &config_file {
        println!("Config File: {}", config_path.display());
    } else {
        println!("Using default embedded configuration.");
    }

    let sim_graph_arc =
        std::sync::Arc::new(tokio::sync::RwLock::new(framework::SimulationGraph::new()));
    let (status_tx_main, status_rx_main) =
        tokio::sync::watch::channel(framework::SimulationStatus::Running);
    let (_status_tx_web, simulation_data, server_handle, web_server_shutdown_tx) =
        framework::start_web_server(sim_graph_arc.clone(), status_tx_main.subscribe()).await?;
    let web_server_shutdown_tx_clone = web_server_shutdown_tx.clone();
    let simulation_task = framework::run_framework(
        simulation_duration_secs,
        time_step_millis,
        config_file,
        status_rx_main,
        simulation_data,
        sim_graph_arc.clone(),
    );

    // Wait for the simulation to finish first
    let simulation_result = simulation_task.await;

    // Signal the web server to shut down after simulation completes
    web_server_shutdown_tx
        .send(framework::SimulationStatus::Stopped)
        .ok();
    web_server_shutdown_tx_clone
        .send(framework::SimulationStatus::Stopped)
        .ok();
    drop(status_tx_main);

    // Now wait for the web server to finish gracefully
    let server_result = server_handle.await;

    if let Err(e) = simulation_result {
        eprintln!("Framework error: {}", e);
        if matches!(e, framework::FrameworkError::ConfigurationError(_)) {
            eprintln!("Please provide a configuration file using the -c or --config-file option.");
            eprintln!("You can use the 'default_config.toml' as a template.");
        }
        std::process::exit(1);
    }

    if let Err(e) = server_result {
        eprintln!("Web server crashed: {:?}", e);
        std::process::exit(1);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    println!("main: CLI parsed, command: {:?}", cli.command);

    match cli.command {
        Some(Commands::Run {
            simulation_duration_secs,
            time_step_millis,
            config_file,
            quiet,
            rt,
        }) => {
            println!("main: Running simulation via Run command.");
            run_simulation_logic(
                simulation_duration_secs,
                time_step_millis,
                config_file,
                quiet,
                rt,
            )
            .await?;
        }
        Some(Commands::Control { command }) => {
            println!("main: Sending control command: {:?}", command);
            let sim_command = match command {
                ControlCommands::Start => framework::SimulationStatus::Running,
                ControlCommands::Pause => framework::SimulationStatus::Paused,
                ControlCommands::Resume => framework::SimulationStatus::Running,
                ControlCommands::Stop => framework::SimulationStatus::Stopped,
            };
            if let Err(e) = framework::send_control_command(sim_command.clone()).await {
                eprintln!("main: Failed to send control command: {}", e);
                std::process::exit(1);
            }
            println!("main: Control command sent: {:?}", sim_command);
        }
        Some(Commands::Scenario { command }) => {
            println!("main: Handling scenario command: {:?}", command);
            match command {
                ScenarioCommands::Save { name, config_file } => {
                    let scenarios_dir = PathBuf::from("scenarios");
                    if !scenarios_dir.exists() {
                        println!(
                            "main: Creating scenarios directory: {}",
                            scenarios_dir.display()
                        );
                        std::fs::create_dir_all(&scenarios_dir)?;
                    }
                    let scenario_path = scenarios_dir.join(format!("{}.toml", name));
                    println!(
                        "main: Copying config to scenario path: {}",
                        scenario_path.display()
                    );
                    std::fs::copy(config_file, &scenario_path)?;
                    println!(
                        "main: Scenario '{}' saved to {}",
                        name,
                        scenario_path.display()
                    );
                }
                ScenarioCommands::Load {
                    name,
                    simulation_duration_secs,
                    time_step_millis,
                } => {
                    let scenario_path = PathBuf::from("scenarios").join(format!("{}.toml", name));
                    if !scenario_path.exists() {
                        eprintln!("main: Scenario '{}' not found.", name);
                        std::process::exit(1);
                    }
                    println!("main: Loading scenario: {}", name);
                    let config_file = Some(scenario_path);
                    run_simulation_logic(
                        simulation_duration_secs,
                        time_step_millis,
                        config_file,
                        false,
                        false,
                    )
                    .await?;
                }
                ScenarioCommands::List => {
                    let scenarios_dir = PathBuf::from("scenarios");
                    if !scenarios_dir.exists() {
                        println!("main: No scenarios directory found.");
                        println!("No scenarios found.");
                        return Ok(());
                    }
                    println!("main: Listing available scenarios.");
                    println!("Available scenarios:");
                    for entry in std::fs::read_dir(scenarios_dir)? {
                        let entry = entry?;
                        let path = entry.path();
                        if let Some(extension) = path.extension() {
                            if extension == "toml" {
                                if let Some(name) = path.file_stem() {
                                    println!("- {}", name.to_string_lossy());
                                }
                            }
                        }
                    }
                }
            }
        }
        None => {
            println!("main: No command provided.");
            println!("No command provided. Use `r-sim --help` for more information.");
        }
    }
    println!("main: Exiting.");
    Ok(())
}
