# Serial Communication

**Serial communication** (UART/RS-232) is one of the most common interfaces for embedded systems. Many sensors, actuators and microcontrollers speak it, and it is the cheapest way to put a simulation and a control computer on the same wire.

## Configuration

```toml
[[tasks]]
type = "Serial"
name = "Link"
port = "/dev/ttyUSB0"
baud_rate = 115200
signals = ["altitude_ft", "vs_fpm", "pitch_deg", "ias_kt"]
read_signals = ["elevator_deg", "throttle", "mode"]
```

| Parameter | Description |
|-----------|-------------|
| `port` | The device: `/dev/ttyUSB0`, `COM3`, or a pseudo-terminal for a bench without hardware |
| `baud_rate` | The rate in bits per second: 9600, 115200, 921600 |
| `signals` | The signals that the task writes, in the order of the frame |
| `read_signals` | The signals that the task reads, in the order of the frame. Empty means "the same as `signals`", which is a symmetric link |
| `solicited` | `false` (the default) writes a frame in every step; `true` writes only in a step that heard the target, and that step answers at once |
| `read_timeout_ms` | How long a step may wait for bytes; `0` reads what the line holds and returns, which is what a solicited link wants |

A task that names no signal writes nothing and reads nothing, and it does not open its port: a plant that only simulates needs no device, and a missing device must not stop it.

## A link that answers instead of broadcasting

A broadcast link writes a frame in every step. That works when the other end can leave the line alone and collect the bytes later, which needs a receive buffer of a frame and, in practice, an interrupt or a DMA stream behind it.

A small target has neither. The USART of an STM32F4, for example, holds one byte of receive data and nothing else, so a byte that arrives while the task is elsewhere is a byte that is gone. Such a target has to ask for the frame it wants, and the plant has to wait to be asked:

```toml
[[tasks]]
type = "Serial"
name = "Link"
port = "/dev/ttyUSB0"
baud_rate = 115200
signals = ["altitude_ft", "vs_fpm"]
read_signals = ["elevator_deg", "throttle", "mode"]
solicited = true
read_timeout_ms = 0
```

The task reads in every step but writes only in the step that heard the target, and it stops reading at the first whole frame instead of waiting for the timeout, because the line is silent after the answer to the request that the target sent. One request draws one answer, and the two ends never leave a byte in the buffer of the other.

`solicited` changes nothing in the frame, and a broadcasting target still works against a solicited plant: the plant answers each frame that it hears.

## A frame is whole, or it waits

A write to a serial port can be short. The transmit buffer of the device, of the driver, or of a pseudo-terminal holds a limited number of bytes, and a task that writes into a full buffer is refused, either with an error or with a count smaller than the frame. The naive answer, keep what went out and drop the rest, is the worst one: the frame arrives cut in half, the decoder of the target spends a CRC failure and a resynchronisation on it, and the demonstration reports a fault of the wire that the wire did not have.

The task therefore writes from a queue. When the line refuses, the step ends with the rest of the frame still in the queue, and the next step finishes it; the frame is late, never broken. `tx_frames` counts a frame when its last byte went out, and the frame carries the time at which it was *built*, so the target can still tell how old the state is.

This is what a pseudo-terminal on a workstation does under load, and it is what a USB serial port does under a scheduler that does not give the plant a whole millisecond: the two ends of a demonstration notice a broken frame much sooner than they notice a late one.

## The frame

The task writes one frame for each step and reads every whole frame that arrives. The layout is fixed and little-endian:

```text
 0  u8  0xA6   magic
 1  u8  0x53   magic
 2  u8  1      version
 3  u8  kind   1 = state
 4  u32 seq    sender's frame counter
 8  u32 t_us   sender's time in microseconds
12  u8  count  signals, at most 32
13  u8  0      reserved
14  4*count   f32 signals, little-endian
..  u16 flags  reserved
..  u16 crc    CRC-16/CCITT-FALSE over every byte before it
```

A frame of four signals is 34 bytes: 3 400 bytes/s at 100 Hz, which a 115 200 baud line carries with room to spare.

## Faults, not retransmission

A serial line gives bytes, not frames. A read can end in the middle of a frame, and a fault can leave the decoder on a byte that is not the magic. The decoder holds the tail until the next read and drops bytes one at a time until it finds the magic again, so one fault costs at most one frame.

The task publishes what it saw, next to the signals of the link:

| Output | Meaning |
|--------|---------|
| `rx_frames` | The frames that passed the CRC |
| `rx_errors` | The frames with a bad CRC, plus the bytes dropped while resynchronising |
| `age_ms` | The time since the last whole frame; `f64::MAX` before the first |
| `tx_frames` | The frames that the task wrote |

There is no retransmission: a link that retransmits cannot be bounded in time.

## A bench without hardware

A pseudo-terminal has no baud rate, so the task opens it as a raw stream instead of a serial port when the serial layer refuses it. The bytes on the wire are the same bytes, which is enough to test the codec, the resynchronisation and the timing of a loop before a board is on the desk.

> **Exercise:** run two processes that share one pseudo-terminal and watch `rx_errors` rise. Explain what the decoder saw.
