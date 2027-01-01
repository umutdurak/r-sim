# UDP Networking

**UDP** (User Datagram Protocol) is a lightweight network protocol commonly used in real-time systems where low latency is more important than guaranteed delivery.

## Configuration

```toml
[[tasks]]
type = "Udp"
name = "Link"
local_addr = "0.0.0.0:49011"
remote_addr = "127.0.0.1:49010"
signals = ["altitude_ft", "vs_fpm", "pitch_deg", "ias_kt"]
read_signals = ["elevator_deg", "throttle", "mode"]
solicited = false
```

| Parameter | Description |
|-----------|-------------|
| `local_addr` | The address this end binds: `0.0.0.0:49011` listens on every interface at that port |
| `remote_addr` | Where the frames go: the peer's address, resolved once when the step loop starts |
| `signals` | The signals that the task writes, in the order of the frame. Empty means "this end writes nothing", which is a listener |
| `read_signals` | The signals that the task reads, in the order of the frame. Empty means "the same as `signals`", which is a symmetric link |
| `solicited` | `false` (the default) writes a frame in every step; `true` writes only in a step that heard the peer, which is a link that answers instead of broadcasting |

The task publishes the signals that it reads and four counters as outputs: `rx_frames` (whole frames decoded), `rx_errors` (datagrams that were not a frame), `age_ms` (the time since the last whole frame) and `tx_frames`.

## A datagram is whole, or it is not a frame

A serial line gives bytes, so a frame can arrive cut in half and the decoder has to hold the tail until the next read. A datagram does not: the network delivers it whole or it drops it, and the other end never sees half of it. The task therefore decodes each datagram on its own, counts a datagram that fails its magic or its CRC as an error, and holds nothing over between the frames of a demonstration. A dropped datagram costs exactly one state, and the next one carries the newer one — which is why the loop is written to tolerate it instead of retransmitting it.

## The frame

The frame is the frame of [Serial Communication](./serial.md#the-frame): magic, version, kind, sequence, time, signals and a CRC-16/CCITT-FALSE over every byte before it. The two ends of a demonstration speak the same frame over a wire or over a socket, so the plant does not know which medium carries it.

## A link that answers instead of broadcasting

A solicited task reads in every step but writes only in the step that heard the peer. That is what a target that polls its line needs, and it keeps answers from piling up: a plant that writes in every step to a peer that answers one frame per request leaves one unread datum per step somewhere, and a socket buffer is finite. A solicited plant has one request in flight at a time.

`solicited` changes nothing in the frame, and a broadcasting peer still works against a solicited plant: the plant answers each frame that it hears. The task itself always sends to `remote_addr`; whether a peer answers at the source of the datagram is a property of that peer — a module that publishes its port to a host does, because the address it sees is not the one the host used.

## Why UDP for Real-Time?

| Property | TCP | UDP |
|----------|-----|-----|
| Delivery guarantee | Yes (retransmits) | No |
| Ordering guarantee | Yes | No |
| Latency | Higher (handshake + retransmit) | Lower (fire-and-forget) |
| Overhead | 20+ bytes header | 8 bytes header |

Real-time systems prefer UDP because:
- A retransmitted packet arriving late is **worse than useless** — the data is stale
- The simulation will produce a new value on the next time step anyway
- Lower latency means tighter control loops

## Typical Applications

- **Flight simulation** data links (DIS/HLA protocols)
- **Autonomous vehicle** sensor data streaming
- **Distributed simulation** inter-node communication
- **Remote monitoring** data transmission

> **Exercise:** Configure two UDP tasks — one on port 18080 and one on 18081 — representing a sender and receiver. Connect them with a dependency, and read `age_ms` at the receiver. What would happen in a real system if UDP packets were dropped, and why does the loop survive it?
