# Task Configuration

Each task is defined as a `[[tasks]]` entry with at minimum a `type` and `name`:

```toml
[[tasks]]
type = "Custom"
name = "MyTask"
```

## Config Fields by Task Type

### Custom
```toml
[[tasks]]
type = "Custom"
name = "Controller"
```

### FMU
```toml
[[tasks]]
type = "Fmu"
name = "PlantModel"
path = "./path/to/library.dylib"
```

### GPIO
```toml
[[tasks]]
type = "Gpio"
name = "Sensors"
pins = [1, 2, 3, 4]
```

### Serial
```toml
[[tasks]]
type = "Serial"
name = "UART_Link"
port = "/dev/ttyUSB0"
baud_rate = 115200
signals = ["altitude_ft", "vs_fpm"]
read_signals = ["elevator_deg", "throttle"]
```

`signals` is what the task writes and `read_signals` is what it reads; leave `read_signals` out for a link that reads the frames it writes. Add `solicited = true` for a link that answers a target only when the target asks, and `read_timeout_ms = 0` to make a step read what the line already holds instead of waiting. See [Serial Communication](../ch05-io/serial.md) for the frame.

### UDP
```toml
[[tasks]]
type = "Udp"
name = "Network"
local_addr = "0.0.0.0:49011"
remote_addr = "127.0.0.1:49010"
signals = ["altitude_ft", "vs_fpm", "pitch_deg", "ias_kt"]
read_signals = ["elevator_deg", "throttle", "mode"]
solicited = false
```

`signals` and `read_signals` are the order of the signals in the frame that the task writes and
reads; see [UDP Networking](../ch05-io/udp.md). The socket is not `connect()`ed, so a peer behind a
published port can answer from the address that it sees, and the frame is the frame of the serial
link: one datagram is one frame.

### Analog
```toml
[[tasks]]
type = "Analog"
name = "DAQ"
channels = [0, 1, 2, 3]
is_input = true
sampling_rate_hz = 10000
```

### ModbusTcp
```toml
[[tasks]]
type = "ModbusTcp"
name = "PLC"
ip_address = "192.168.1.100"
port = 502
```

## How Serde Tag Dispatch Works

The `type` field is used by Serde's tagged enum deserialization:

```rust
#[derive(Deserialize)]
#[serde(tag = "type")]
pub enum TaskConfig {
    Custom(CustomConfig),
    Fmu(FmuConfig),
    Gpio(GpioConfig),
    // ...
}
```

Any unrecognized `type` value produces a clear deserialization error.
