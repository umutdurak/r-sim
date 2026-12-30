// SPDX-FileCopyrightText: 2026 Umut Durak
// SPDX-License-Identifier: MIT
//! The frame of the hardware-in-the-loop link (REQ-HIL-LINK).
//!
//! One frame carries the whole signal set of a simulation step in both directions, so a plant and
//! a target exchange state without sharing memory. The layout is fixed and little-endian:
//!
//! ```text
//!  0  u8  0xA6   magic
//!  1  u8  0x53   magic
//!  2  u8  1      version
//!  3  u8  kind   1 = state, other values are reserved
//!  4  u32 seq    sender's frame counter, modulo 2^32
//!  8  u32 t_us   sender's time in microseconds
//! 12  u8  count  signals, at most 32
//! 13  u8  0      reserved
//! 14  4*count   f32 signals, little-endian
//! ..  u16 flags  reserved, 0
//! ..  u16 crc    CRC-16/CCITT-FALSE over every byte before it
//! ```
//!
//! A frame of six signals is 42 bytes: 4000 bytes/s at 100 Hz, which a 115200 baud line carries with
//! room to spare.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The first magic byte of a frame.
pub const MAGIC_0: u8 = 0xA6;
/// The second magic byte of a frame.
pub const MAGIC_1: u8 = 0x53;
/// The version of the layout that this module encodes.
pub const VERSION: u8 = 1;
/// The kind of a frame that carries a state.
pub const KIND_STATE: u8 = 1;
/// The most signals that one frame carries.
pub const MAX_SIGNALS: usize = 32;
/// The length of the fixed part of a frame, before the signals.
pub const HEADER_LEN: usize = 14;

/// Gives the length of a frame that carries `count` signals.
pub fn frame_len(count: usize) -> usize {
    HEADER_LEN + 4 * count + 4
}

/// Gives the CRC-16/CCITT-FALSE of `bytes`: polynomial 0x1021, initial value 0xFFFF, no reflection.
pub fn crc16(bytes: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for byte in bytes {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// A state that a frame carries.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// The sender's frame counter.
    pub seq: u32,
    /// The sender's time in microseconds.
    pub t_us: u32,
    /// The kind of the frame.
    pub kind: u8,
    /// The reserved flags of the frame.
    pub flags: u16,
    /// The signals of the frame, in the order of the configuration.
    pub values: Vec<f32>,
}

impl Frame {
    /// Gives the bytes of the frame.
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        if self.values.len() > MAX_SIGNALS {
            return Err(format!(
                "{} signals, at most {MAX_SIGNALS}",
                self.values.len()
            ));
        }
        let mut bytes = Vec::with_capacity(frame_len(self.values.len()));
        bytes.push(MAGIC_0);
        bytes.push(MAGIC_1);
        bytes.push(VERSION);
        bytes.push(self.kind);
        bytes.extend_from_slice(&self.seq.to_le_bytes());
        bytes.extend_from_slice(&self.t_us.to_le_bytes());
        bytes.push(self.values.len() as u8);
        bytes.push(0);
        for value in &self.values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&self.flags.to_le_bytes());
        let crc = crc16(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        Ok(bytes)
    }

    /// Gives the frame of `bytes`, when they hold exactly one whole frame and the CRC holds.
    pub fn decode(bytes: &[u8]) -> Option<Frame> {
        if bytes.len() < HEADER_LEN + 4 {
            return None;
        }
        if bytes[0] != MAGIC_0 || bytes[1] != MAGIC_1 || bytes[2] != VERSION {
            return None;
        }
        let count = usize::from(bytes[12]);
        if count > MAX_SIGNALS || bytes.len() != frame_len(count) {
            return None;
        }
        let crc_at = bytes.len() - 2;
        let expected = u16::from_le_bytes([bytes[crc_at], bytes[crc_at + 1]]);
        if crc16(&bytes[..crc_at]) != expected {
            return None;
        }
        let mut values = Vec::with_capacity(count);
        for index in 0..count {
            let at = HEADER_LEN + 4 * index;
            let four: [u8; 4] = bytes[at..at + 4].try_into().ok()?;
            values.push(f32::from_le_bytes(four));
        }
        let flags_at = crc_at - 2;
        Some(Frame {
            seq: u32::from_le_bytes(bytes[4..8].try_into().ok()?),
            t_us: u32::from_le_bytes(bytes[8..12].try_into().ok()?),
            kind: bytes[3],
            flags: u16::from_le_bytes([bytes[flags_at], bytes[flags_at + 1]]),
            values,
        })
    }
}

/// Counts the frames and the faults of one link.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinkCounters {
    /// The number of whole frames that passed the CRC.
    pub frames: u64,
    /// The number of bytes that a resynchronisation dropped.
    pub resyncs: u64,
    /// The number of frames whose CRC failed.
    pub crc_errors: u64,
    /// The number of frames whose sequence number skipped at least one value.
    pub gaps: u64,
}

/// Collects the bytes of a stream and yields the frames in it, resynchronising after a fault.
///
/// A serial line gives bytes, not frames: a read can end in the middle of a frame, and a fault can
/// leave the decoder on a byte that is not the magic. The decoder holds the tail until the next
/// read, and it drops bytes one at a time until it finds the magic again, so one fault costs at most
/// one frame.
pub struct Decoder {
    buffer: VecDeque<u8>,
    counters: LinkCounters,
    last_seq: Option<u32>,
    last_at: Option<Instant>,
}

impl Default for Decoder {
    fn default() -> Decoder {
        Decoder::new()
    }
}

impl Decoder {
    /// Gives an empty decoder.
    pub fn new() -> Decoder {
        Decoder {
            buffer: VecDeque::new(),
            counters: LinkCounters::default(),
            last_seq: None,
            last_at: None,
        }
    }

    /// Gives the counters of the decoder.
    pub fn counters(&self) -> LinkCounters {
        self.counters
    }

    /// Gives the time since the last whole frame, or `None` before the first frame.
    pub fn age(&self) -> Option<Duration> {
        self.last_at.map(|at| at.elapsed())
    }

    /// Adds bytes to the decoder, and gives the frames that they complete.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Frame> {
        self.buffer.extend(bytes);
        let mut frames = Vec::new();
        loop {
            // Drop the bytes before the magic: a line that starts in the middle of a frame or after
            // a fault has no other way back in step.
            while let Some(front) = self.buffer.front() {
                if *front == MAGIC_0 {
                    break;
                }
                self.buffer.pop_front();
                self.counters.resyncs += 1;
            }
            if self.buffer.len() < HEADER_LEN {
                return frames;
            }
            if self.buffer[1] != MAGIC_1 {
                self.buffer.pop_front();
                self.counters.resyncs += 1;
                continue;
            }
            let count = usize::from(self.buffer[12]);
            if count > MAX_SIGNALS {
                self.buffer.pop_front();
                self.counters.resyncs += 1;
                continue;
            }
            let len = frame_len(count);
            if self.buffer.len() < len {
                return frames;
            }
            let bytes: Vec<u8> = self.buffer.iter().take(len).copied().collect();
            match Frame::decode(&bytes) {
                Some(frame) => {
                    self.buffer.drain(..len);
                    self.counters.frames += 1;
                    if let Some(last) = self.last_seq {
                        if frame.seq != last.wrapping_add(1) {
                            self.counters.gaps += 1;
                        }
                    }
                    self.last_seq = Some(frame.seq);
                    self.last_at = Some(Instant::now());
                    frames.push(frame);
                }
                None => {
                    // The CRC failed: drop the first byte and look for the next magic.
                    self.buffer.pop_front();
                    self.counters.crc_errors += 1;
                    self.counters.resyncs += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Frame {
        Frame {
            seq: 7,
            t_us: 1_234_567,
            kind: KIND_STATE,
            flags: 0,
            values: vec![35_000.0, -120.5, 250.25, 2.5, -1.5, 0.75],
        }
    }

    #[test]
    fn a_frame_round_trips() {
        let bytes = frame().encode().expect("the frame encodes");
        assert_eq!(bytes.len(), 42);
        assert_eq!(Frame::decode(&bytes), Some(frame()));
    }

    #[test]
    fn the_crc_of_a_frame_holds_the_known_vector() {
        // CRC-16/CCITT-FALSE of "123456789" is 0x29B1.
        assert_eq!(crc16(b"123456789"), 0x29B1);
    }

    #[test]
    fn a_frame_with_a_flipped_byte_is_refused() {
        let mut bytes = frame().encode().expect("the frame encodes");
        bytes[20] ^= 0x01;
        assert_eq!(Frame::decode(&bytes), None);
    }

    #[test]
    fn the_decoder_waits_for_the_tail_of_a_frame() {
        let bytes = frame().encode().expect("the frame encodes");
        let mut decoder = Decoder::new();
        assert!(decoder.push(&bytes[..17]).is_empty());
        let frames = decoder.push(&bytes[17..]);
        assert_eq!(frames, vec![frame()]);
        assert_eq!(decoder.counters().frames, 1);
        assert_eq!(decoder.counters().resyncs, 0);
    }

    #[test]
    fn the_decoder_finds_the_next_frame_after_garbage() {
        let bytes = frame().encode().expect("the frame encodes");
        let mut decoder = Decoder::new();
        let mut stream = vec![0x00, 0xFF, 0x53, 0xA6, 0x12];
        stream.extend_from_slice(&bytes);
        stream.extend_from_slice(&bytes);
        let frames = decoder.push(&stream);
        assert_eq!(frames.len(), 2);
        assert!(decoder.counters().resyncs > 0);
    }

    #[test]
    fn the_decoder_counts_a_gap_in_the_sequence() {
        let mut first = frame();
        let mut second = frame();
        first.seq = 1;
        second.seq = 4;
        let mut decoder = Decoder::new();
        decoder.push(&first.encode().expect("the frame encodes"));
        decoder.push(&second.encode().expect("the frame encodes"));
        assert_eq!(decoder.counters().frames, 2);
        assert_eq!(decoder.counters().gaps, 1);
    }
}
