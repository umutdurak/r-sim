# Hardware-in-the-Loop and Beyond

This chapter explores advanced simulation methodologies that build on r-sim's foundations: a loop that keeps a step on a general-purpose operating system, and a link that puts a real control computer in the loop.

## Asking the operating system for real time

`--rt` asks the kernel for the two things that a loop needs and that an ordinary process does not have:

- `mlockall(MCL_CURRENT | MCL_FUTURE)`, so that no page of the process is ever paged out in the middle of a cycle.
- `SCHED_FIFO` at priority 50, so that the loop preempts ordinary work instead of waiting for a time slice.

Both need privilege; an unprivileged run continues with a warning, which is what a laptop gives. The timing record then says what the loop actually did: a workstation wakes a cycle a couple of milliseconds late with a timer resolution of about a millisecond, and a Raspberry Pi with `PREEMPT_RT` does better. Comparing the two records is the exercise; the numbers, not the adjectives.

## A link to a real target

The frame of the serial link carries the whole signal set of a step in both directions (see [Serial Communication](ch05-io/serial.md)), so a plant can hand its state to a control computer and take a command back without sharing memory. The plant feeds the link directly, the link feeds the plant through a memory block, and the topological sort is happy because the loop has a place where a value waits one cycle — which is exactly what a wire does.

A demonstration of the whole chain, with the plant, the target and the bench, is the `avio-hil` project.
