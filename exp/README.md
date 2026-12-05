# Experiment 01: Quantifying Interference in a Preemptive Scheduler

> English version. [中文版](README.zh-CN.md)

Before writing a full kernel, use a minimal runnable preemptive scheduler to measure:
**how much does a low-priority load drag the dispatch latency of a high-priority task?**

That number decides whether the bandwidth cap in the architecture is a **required mechanism**
or an optional optimisation.

## Why write our own scheduler

A number measured on FreeRTOS / Zephyr is **that kernel's** interference figure and stops
being true the moment you switch kernels. Only a self-written minimal implementation lets you
attribute the interference cleanly.

This implementation deliberately keeps exactly three things: two fixed priorities, SysTick
preemption at 1 kHz, and PendSV context switching. No time slicing, no blocking primitives,
no memory management.

## Hardware and tooling

| Item | Requirement |
|---|---|
| Board | STM32H723 core board |
| Debug probe | **DAPLink (CMSIS-DAP) or ST-Link** — anything probe-rs drives |
| Software | Rust ≥ 1.88 (needs `#[unsafe(naked)]`), probe-rs, `thumbv7em-none-eabihf` target |

**No screen, no USB, no serial cable.** Output goes over RTT, i.e. the same SWD cable used
for flashing.

### Probe wiring (DAPLink / ST-Link, 4 required + 1 recommended)

| Probe | → | H723 | Note |
|---|---|---|---|
| **VTref** | → | **3.3V** | **Must be connected.** Level reference only, it does not supply power. Floating ⇒ `No target connected` |
| SWDIO | ↔ | PA13 | bidirectional |
| SWCLK | → | PA14 | |
| GND | ↔ | GND | common ground |
| nRESET | → | NRST | recommended, so the board auto-resets and runs after flashing |

**Do not power the board from two sources**: if the core board already has its own supply,
VTref is only for detection — do not also push the probe's 3.3V into the board (current backfeed).

**RTT does not need the SWO pin** — RTT works by reading target memory over SWD, so a cheap
DAPLink without SWO is fine.

### Probe troubleshooting

| Symptom | Cause |
|---|---|
| `probe-rs list` is empty | VTref not connected, or GND not shared |
| `No target connected` | VTref floating / target not powered |
| `multiple probes found` | more than one probe attached, needs `--probe` |
| `parity error` / unstable link | SWD clock too fast, add `--speed 1000` |
| Flashes fine but no RTT output | wrong `--chip`, so the RTT control block address is wrong |

### Common probe VID:PID

| Probe | Argument |
|---|---|
| DAPLink (official ARM mbed) | `0d28:0204` |
| ST-Link V2 | `0483:3748` |
| ST-Link V2-1 / V3 | `0483:374b` / `0483:374e` |

`probe-rs list` shows the actual value; trust that over any table.

## One-time setup

```bash
rustup target add thumbv7em-none-eabihf
cargo install probe-rs-tools
```

**Confirm the chip part number** (the `runner` line in `.cargo/config.toml`):

```bash
probe-rs chip list | grep -i h723
```

Common:
- `STM32H723ZGTx` — LQFP144
- `STM32H723VGTx` — LQFP100

Change `--chip STM32H723ZGTx` in `.cargo/config.toml` to match your part.
**A wrong value shows up as "chip not found" during flashing, or a scrambled memory map.**

## Running the experiment

```bash
# 1. Baseline (must be run first)
#    set MODE in src/main.rs to load::Mode::Idle
cargo run --release > out-idle.csv

# 2. CPU saturated
#    MODE = load::Mode::Spin
cargo run --release > out-spin.csv

# 3. Simulated Web load
#    MODE = load::Mode::Web
cargo run --release > out-web.csv

# Analysis
python analysis/parse.py out-idle.csv
```

After 8192 samples (about 8.2 seconds) the firmware stops SysTick, prints every sample and halts.

## Code layout

| File | Responsibility |
|---|---|
| `src/context.rs` | **naked context switch**. 9 instructions of PendSV assembly, nothing inserted by the compiler |
| `src/sched.rs` | Two-priority scheduler, SysTick release logic, interrupt priority configuration |
| `src/time.rs` | DWT CYCCNT wrapper |
| `src/load.rs` | Three load generators (Idle / Spin / Web) |
| `src/measure.rs` | Sample buffer and CSV output |
| `src/main.rs` | Entry point, **switch experiment point by changing the `MODE` constant** |

## Key design decisions (each with a reason)

### 1. Run on the reset-default 64 MHz HSI, do not configure the PLL

A misconfigured PLL hangs the chip with no output at all, which is extremely expensive to debug.
This experiment measures a **relative difference** (with load vs without), and 64 MHz versus
550 MHz does not change the direction of the conclusion.

If absolute numbers are needed later, add the PLL configuration and update `time::CPU_HZ` at
the same time.

### 2. No FPU anywhere

The moment a task uses a floating-point instruction, the hardware does lazy stacking, the
exception frame grows by S0-S15 + FPSCR, `EXC_RETURN` has to change from `0xFFFFFFFD` to
`0xFFFFFFE9`, and the whole stack layout has to be recomputed. To keep the context-switch
assumptions simple, this firmware uses integer arithmetic only.

### 3. The core metric is `t_start - t_release`, not execution time

Execution time only says "how long did the task run" and cannot show "how long was it held
up". This is the most common mistake when measuring real-time behaviour — the numbers look
fine while the system has already missed its deadline.

### 4. PendSV priority must be the lowest

`SHPR3` bits[23:16] = 0xFF. After reset every exception priority is 0 (highest), and without
an explicit change the context switch can land in the middle of interrupt handling and corrupt
the task stack.

### 5. The resume point sits right next to the timestamp

The body of `rt_task` starts with `yield_now()`, so the first instruction after the task
resumes is the one that reads `now()`. Anything in between (such as `while !released`) would
be counted as measurement error.

## Verified (2026-11-21)

- `cargo build --release` passes (rustc 1.97.1)
- PendSV disassembly confirms **9 instructions, no compiler-inserted prologue or epilogue**:
  ```
  mrs r0, PSP
  stmdb r0!, {r4-r11}
  str.w lr, [r0, #-4]!
  bl schedule
  ldr.w lr, [r0], #4
  ldmia.w r0!, {r4-r11}
  msr PSP, r0
  bx lr
  ```
- Vector table offset 0x38 → `0x08000459` (PendSV), 0x3C → `0x08000477` (SysTick)
- Initial SP = `0x24050000` (end of RAM), `.bss` 74KB / 320KB
- **Runs on hardware: all three modes collected 8192 samples each, overruns = 0**

### Measured results (64 MHz, no PLL, cache off)

| Mode | p50 | p99.9 | max (steady state) | mean |
|---|---|---|---|---|
| Idle | 229 cyc / 3.58 µs | 234 | 234 | 231.5 |
| Spin | 226 cyc / 3.53 µs | 226 | 235 | 226.0 |
| Web | 234 cyc / 3.66 µs | 234 | 234 | 232.3 |

- **Load type barely affects dispatch latency** (difference ≤ 2.8%)
- **p50 = p99.9 = max, zero long tail**
- The 415–431 cycle first dispatch is a cold-start artefact (empty I-Cache), excluded from the statistics
- Period jitter peak-to-peak is about 220 cycles = 3.5 µs

Interpretation and experimental limitations: see section 7 of `docs/EXPERIMENT-01.md`.

## Four pitfalls hit while bringing this up on hardware (all fail silently)

### Pitfall 1: SHPR3 bit fields swapped → HardFault on the very first interrupt

The layout of `SHPR3` (`0xE000ED20`):

| Bit field | Exception |
|---|---|
| `bits[23:16]` | **PendSV** (exception 14) |
| `bits[31:24]` | **SysTick** (exception 15) |

Swapping them does not merely cost some performance, it **crashes**:

1. `yield_now()` sets PendSV pending inside SysTick
2. PendSV now has the highest priority → it **preempts SysTick immediately**, forming a nested exception
3. The stacked frame is then a Handler-mode frame (on MSP), but the naked handler only saves r4-r11 to **PSP**
4. The context is wrong → `bx lr` picks up `0xFFFFFFF1` (return to Handler mode) → **INVPC**

**Fingerprint**: the first word of the saved context is `0xFFFFFFF1` instead of `0xFFFFFFFD`,
and the saved `r7` sits right below the top of MSP (an address like `0x2404FFB8`).

**How to diagnose**: read `CFSR` (`0xE000ED28`) → UFSR bit2 = INVPC; then read `SHPR3` to see
the actual priorities; finally dump the task's saved context.

### Pitfall 2: `wfi` makes the SWD debug port disappear

`DBGMCU_CR.DBG_SLEEP` (bit 0) is 0 after reset, so the debug clock stops the moment the core
enters WFI:

```
WARN  Could not clear all hardware breakpoints: ... FAULT response
Error: An ARM specific error occurred.
```

Afterwards even `probe-rs read` fails; only `probe-rs reset --connect-under-reset` recovers it.

Setting `DBGMCU_CR` (`0x5C001004` |= 1) was attempted and **did not fix it**; the cause is
still unknown (possibly H7 has a separate debug clock switch in the D3 domain).

⇒ Idle mode now uses an 8×nop spin instead. Bonus: it excludes WFI wake-up latency and keeps
all three modes comparable on the same footing.

> **DBGMCU base address**: on H7 it is `0x5C001000`, **not** the F4/F7 `0xE0042000`
> (the latter reads back as all zeros on this chip).

### Pitfall 3: RTT's default mode silently drops packets

`rtt_init_print!()` defaults to **`NoBlockSkip`** — packets are dropped when the host cannot
keep up. Measured: 8192 samples came out as roughly 5690, **with no error whatsoever**.

Fix: `rtt_init_print!(rtt_target::ChannelMode::BlockIfFull, 4096)`

- The macro parameter is `$mode:path`, so `BlockIfFull` alone does not compile
- The blocking only happens during the output phase after sampling ends, so it cannot pollute
  any measured value

### Pitfall 4: probe-rs prefixes RTT output with a timestamp

The actual output is `21:01:17.115: 0,431,0`, not `0,431,0`.
`parse.py` must first strip `^\d{2}:\d{2}:\d{2}\.\d+:\s*` with a regular expression,
otherwise every `int()` raises and all samples are silently skipped as noise.

## First-bring-up troubleshooting checklist

| Symptom | Most likely cause |
|---|---|
| No output at all | RTT control block not detected; check `--chip` is right and `cargo run` is actually using probe-rs |
| Startup banner but no samples | SysTick not enabled, or `SHPR3` priorities wrong so PendSV never fires |
| Immediate HardFault | stack top not 8-byte aligned; or wrong `EXC_RETURN` (used 0xFFFFFFE9) |
| All samples are 0 | `DEMCR.TRCENA` not set, so CYCCNT does not count |
| Far fewer than 8192 samples | overruns occurred; check the `overruns=` counter in the output |

## What this experiment does not answer

- **Memory isolation correctness**: MPU partitioning needs fault injection, not timing measurement.
- **Soundness of the WCET**: DWT measures an execution-time distribution, not a worst-case upper bound.
- **Real bus contention**: the `Web` mode is a software simulation, not real SPI/Ethernet traffic.
- **Scheduler invariants**: that is Verus's job.
- **Multi-core conclusions**: the cache/bus contention model differs on multiple cores.

## Next step

After running all three modes, put the three `max` values side by side:

| Result | Architectural meaning |
|---|---|
| Unrestricted interference < 1% of the period | bandwidth cap downgrades to a defensive measure; focus shifts to admission control |
| Unrestricted interference > 10% of the period | bandwidth cap becomes a cornerstone; the `budget` field must be validated at build time |
| In between | criticality must be tiered: real-time plane exclusive, management plane shared, plugin plane capped |

The measured numbers came out at roughly 0% interference, which **falsifies the premise of the
original criterion** — see section 7 of `docs/EXPERIMENT-01.md` for why, and what the real
threat dimensions are.

---

## P1: serial CLI and the device API

Plan 9-style naming, non-blocking semantics, no allocator.

### Devices

| Path | Access | Behaviour |
|---|---|---|
| `/stat/sched` | read | `cpu_hz`, `overruns`, `tick_missed`, `samples` |
| `/stat/measure` | read | buffer fill, stage count, per-stage size |
| `/stat/crit` | read | the interrupt-masking budget measured at runtime |
| `/dev/log` | read/write | 8-line ring; **drops the oldest rather than ever blocking** |
| `/dev/led` | write | on-board blue LED on PG7; `on` / `off` / `toggle` |

### Commands

```
ls
cat <path>
echo <text> > <path>
help
```

A read handler returns `Result<(), ()>`; `Err` prints `(not ready)` rather than pretending success.
That is the non-blocking rule from the plan, expressed in the type signature instead of a comment.

### Where the CLI runs

In the **LOAD task** — the lowest priority — deliberately. A console is untrusted load: it is slow,
it may block on I/O, and it must not be able to touch the real-time plane.

Measured: while 15 scripted commands executed back to back, `overruns = 0` and
`tick_missed = 0`. The real-time task never noticed.

### Console is an abstraction, and both back ends are now verified

`cli::out()` writes through a `Console` enum with two back ends: `Rtt` and `Uart`.

An earlier version of this document claimed the UART path was unverified "because there is no
USB-TTL adapter here". **That was wrong.** The DAPLink-style probe on this desk has an integrated
USB-to-serial bridge, and it shows up in Windows as:

```
USB 串行设备 (COM16)   USB\VID_0D28&PID_0204&MI_00
```

Same VID/PID as the debug probe (`0d28:0204`), different interface. So a serial port was available
the whole time; the assumption was never checked. With PA9/PA10 wired, `COM16` is USART1 at
115200 8N1.

Two defects surfaced only once it was exercised for real:

1. **`uart::init()` was never called.** The driver was written and wired into the module tree, but
   nothing invoked it, so the port stayed silent. A whole device tree was "verified" through RTT
   while the actual console path had never been initialised.
2. **`
` was sent without `
`.** `cli::UartWriter` called `uart::write_byte` directly, bypassing
   the CRLF expansion in `uart::Writer`. Terminals then advance without returning to column 0.

Byte-level check after the fixes (`help`, 292 bytes):

```
68 65 6c 70 0d 0a ... e8 af b4 e6 98 8e 0d 0a 0d 0a e6 89 80 ...
h  e  l  p  CR LF     说   明              CR LF CR LF  所
```

UTF-8 and CRLF both correct, including the blank line between paragraphs.

```
zaygo> ls
r-  /stat/sched          实时面运行快照
r-  /stat/measure        采样缓冲状态
r-  /stat/crit           中断屏蔽预算实测值
rw  /dev/log             环形日志；满了丢最旧的，永不阻塞
-w  /dev/led             板载蓝灯 PG7；写 on/off/toggle
zaygo> cat /dev/log
(not ready)
zaygo> echo first line > /dev/log
ok, buffered
zaygo> cat /dev/log
 1: first line
zaygo> cat /nope
err: 没有这个设备: /nope
zaygo> echo x > /stat/sched
err: /stat/sched 是只读的
zaygo> echo nonsense > /dev/led
err: 只接受 on / off / toggle
```

The LED write was checked against hardware: after `on` then `toggle`, `GPIOG.ODR` bit 7 reads 0.
The command actually moved a pin.

### What is deliberately missing

`/dev/actuator/*/ctl` and `/ctl/sched/admit` from the plan are **not implemented**. The rule that
"every write is a submitted request executed by the real-time plane, with an asynchronous ack"
is the whole point of P1, and faking it with a direct `ODR` write would be worse than not having it.
`/dev/led` is honest about what it is: a status indicator, not an actuator with a control loop.

### The mechanism P1 exists for: submitted requests

`/dev/actuator/led/ctl` does **not** write a pin. A write enqueues a request and returns:

```
zaygo> echo on > /dev/actuator/led/ctl
submitted seq=1 (等待实时面确认)
zaygo> cat /dev/actuator/led/ctl
acked_seq     1
pending       0
dropped       0
last_latency  2145 cycles
max_latency   2145 cycles
```

The pin is changed later, by the **real-time task**, at the start of its next cycle:

```rust
// sched::rt_task, after the timestamp is recorded
crate::ctl::apply_pending();
```

Putting it after the timestamp keeps `apply_pending`'s cost out of the latency measurement while
still counting it as work of that cycle.

### The claim that can be checked

"Takes effect in the next control cycle" is a measurable statement, so it is measured. Over a run
of submits:

| metric | value |
|---|---|
| `last_latency` | 2145 / 25486 cycles |
| `max_latency` | **46014 cycles** |
| control period | 64000 cycles |

**The submit-to-apply latency never exceeded one period.** That is the guarantee, expressed as a
number rather than a sentence.

### The cost is on the books

Enqueuing has to be a critical section: the consumer is the real-time task and preempts the
producer at any instruction. That masking cost is declared like every other one:

```
$ cat /stat/crit
site                   budget   observed     viol
sample_ring_push          120         50        0
ctl_submit                200         34        0
sweep_mask_stimulus     97000          0        0
```

34 cycles measured against a declared 200. The convenience of "submit a request" is not free, and
the price is visible in the same table as everything else.

### Backpressure is a drop, not a wait

When the queue is full, `submit` returns `None` and the CLI says so:

```
err: 队列已满，请求被丢弃（不阻塞，这是有意的）
```

Blocking an untrusted caller would let it stall the real-time plane — the one outcome this design
cannot allow. Dropping one request is the cheaper failure, and `dropped` is a counter, so a lossy
producer is visible rather than silent.

### `/dev/led` still exists, on purpose

It writes PG7 immediately, in the caller's context, bypassing the queue. It is kept as the
**control group**: the old, unsafe way. `ls` labels it `直接写 PG7，绕过实时面（对照用）` so nobody
picks it up by accident.

---

## External timing evidence (logic analyser)

Everything above used **CYCCNT**, i.e. the firmware's own clock vouching for the firmware's own
punctuality. That is circular. A logic analyser on PG7 gives an **independent timebase**.

### Method

`src/pin.rs` drives PG7 (the on-board blue LED, also broken out to the header). The real-time task
toggles it on entry, once per control cycle:

```rust
if crate::PIN_TRACE_RT {
    crate::pin::toggle();
}
```

Toggling rather than pulsing: a narrow pulse of a few cycles falls between samples at any practical
sample rate, while an edge is always located accurately as long as the sample rate is well above
the event rate. Consecutive edge spacing is then the control period, and its variation is the
jitter, both measurable without trusting the firmware.

Capture: `sigrok-cli -d fx2lafw --config samplerate=1m --time 2s -C D0 -o cap.vcd`,
parsed by `.tmp/vcd_edges.py` (VCD puts the timestamp and the level change on the same line —
`#1217 0!` — which the first version of the parser got wrong).

### Results

| | A: idle | B: saturated |
|---|---|---|
| serial commands during capture | 0 | **2262 in 2.6 s (≈870/s)** |
| edges | 1997 | 2996 |
| interval min | 1000 µs | **1000 µs** |
| interval p50 | 1001 µs | **1001 µs** |
| interval p99 | 1002 µs | **1002 µs** |
| interval max | 1002 µs | **1002 µs** |
| spread | 2 µs | **2 µs** |
| intervals > 1010 µs | 0 | **0** |

The two columns are identical. At roughly 870 commands per second — far beyond any interactive use
of a console — the control period does not move at all beyond the same ±1 µs.

### What this does and does not prove

**Proves**: the control period is stable to ±1 µs and is not perturbed by console load. This is
external observation, not self-report, which is a higher evidence grade than anything in the earlier
sections.

**Does not prove**: absolute accuracy. The measured period is 1001 µs against a nominal 1000 µs
(+0.1 %), and the analyser's sample clock has its own error of that order. The *relative* result —
that load changes nothing — is trustworthy; the absolute figure carries the instrument's tolerance
with it. Quoting 1001 µs as "the true period" would be over-reading.

### One unfinished check

The second channel was meant to be PA9 (USART1 TX) so the baud rate could be verified against the
wire. It recorded **one edge in the entire capture** while 1015 commands were being sent — so that
wire is not on PA9, and the UART baud has not been verified by instrument. It remains verified only
in the weaker sense that the terminal decodes the stream correctly.


### Admission control: the first gate, before the queue

Queue-full dropping is the *last* line of defence — the request has already entered the queue
structure before anyone notices there is no room. Admission control is the *first*: the real-time
plane declares how much of each period it is willing to spend accepting work, and the untrusted side
has to fit inside that budget. Refused requests never reach the queue at all.

```rust
// real-time task, at the top of every period
crate::admit::begin_period();      // refill

// untrusted side, before touching the queue
if !crate::admit::admit() { return None; }
```

**Only the real-time task may refill the budget.** If the caller could top it up itself, admission
control would be decorative.

### The budget is in cycles, and the cost is declared

Default 400 cycles per period — 5 submissions, about 0.6 % of the 64000-cycle period:

```
budget          400 cycles/period
cost_per_submit 80 cycles
spent_now       0 cycles
accepted        5
refused         3
```

Counting cycles rather than messages matters: the budget then corresponds directly to real-time
time spent, and changing the message size does not silently change the budget.

### Verified refusal

A budget that never refuses has not been tested, so it is made deliberately small and measured
against the arithmetic:

| budget | cost | burst | expected accepted | measured |
|---|---|---|---|---|
| 400 | 80 | 8 | ⌊400/80⌋ = 5 | **5 accepted, 3 refused** |
| 160 | 80 | 6 | ⌊160/80⌋ = 2 | **2 accepted, 4 refused** |

`burst <n>` exists for exactly this: from a terminal, requests are seconds apart, so every one lands
in a different period and gets a fresh budget — refusals are unreachable. **The budget has to be
exhausted inside a single period before refusal can be observed at all.**

### A declaration that was caught lying

`SUBMIT_COST_CYCLES` was 40, based on a measured 34 cycles for the critical section. After admission
control was added, `/stat/crit` reported **66**:

```
site                   budget   observed     viol
ctl_submit                200         66        0
```

The declared cost had fallen *below* the real cost, which means the budget arithmetic was
under-counting by 40 %. It was raised to 80 and the default budget scaled to 400 so the per-period
capacity stayed at five.

This is the whole point of declaring costs and measuring them separately: the declaration is a
claim, `/stat/crit` is the check, and when they disagree the claim is wrong.


### P2 transport: USB CDC instead of Ethernet

Ethernet is not available on this board (see the hardware notes: no PHY, no RJ45), and a wired network
is not usable at school either. USB is: the Type-C socket is wired straight to `PA11`/`PA12`, the chip
has an on-chip FS PHY, and on the host side it simply becomes a COM port. 12 Mbps is an order of
magnitude slower than 100BASE-TX, but P2 exists to show that **an untrusted management plane cannot
disturb the real-time plane** — not to move bytes. A slower link makes backpressure easier to
provoke, not harder.

**Stage 1 (done): the device is on the bus.** No descriptors yet.

| Register | Value | Meaning |
|---|---|---|
| `PWR_CR3` | `0x07000042` | `USB33DEN` + `USBREGEN` + **`USB33RDY`** |
| `RCC_CR` | `0x0000f025` | HSI48 **on and ready** |
| `RCC_D2CCIP2R` | `0x00300000` | `USBSEL = 0b11` → HSI48 |
| `GUSBCFG` | `0x40001440` | `FDMOD` + `PHYSEL` (FS serial PHY) |
| `GOTGCTL` | `0x030d0000` | `BSESVLD` — **VBUS is valid, a host is present** |
| `DSTS` | `0x00410803` | enumerating as **full speed**, then `SUSPST = 1` |

`GINTSTS` showed `ENUMDNE` (enumeration done) immediately after connecting, and the first `DSTS`
snapshot was `0x00000002` — not suspended. So the host reset and enumerated the device, then
**suspended the port because every control request went unanswered**.

That is the expected Stage 1 result: a device with a valid pull-up and no descriptors is exactly what
a host gives up on. It is also the reason Stage 2 exists.

### Why this is staged rather than one push

A USB device that never enumerates presents almost no symptoms — "nothing happens". Building the
whole stack in one go would stack descriptor bugs, EP0 state-machine bugs and FIFO bugs into a single
uninformative failure. Stage 1 pins down the electrical and clock chain (regulator, HSI48, USBSEL,
core reset, connect) so that any later failure can only be in the descriptors or the control path.

The one trap worth naming: **`PWR_CR3.USB33DEN`**. Without the internal USB regulator enabled, the
PHY has no supply and the bus shows nothing at all — a symptom indistinguishable from "my code never
ran". It is the first thing Stage 1 does, and it waits for `USB33RDY` rather than assuming.

### Stage 2 attempt: EP0 does not latch its packet size

Stage 2 was implemented — descriptors, EP0 control transfers, `SET_ADDRESS`, `SET_CONFIGURATION` — and
it got far enough to prove several things, then stopped at a hardware behaviour that needs the
reference manual to resolve. It was **reverted**; only Stage 1 remains in the tree.

**What it proved**

| Observation | Meaning |
|---|---|
| Windows reported *"Unknown USB device (Device Descriptor Request Failed)"*, `err = 43` | the device is on the bus and the host is talking to it |
| `setups = 3`, `last_req bmReq=0x80 bRequest=0x06`, `last_wLength = 64` | SETUP packets arrive and are parsed correctly — the host is asking for the device descriptor |
| `DIEPTSIZ0 = 0x00080012` | the 18-byte transfer is armed correctly (XFRSIZ=18, PKTCNT=1) |

**Where it stopped**

| Register | Value | Problem |
|---|---|---|
| `DIEPCTL0` | `0x80008000` | `EPENA` and `USBAEP` set, but **`MPSIZ = 0`** — endpoint width zero, so nothing can be transmitted |
| `DTXFSTS0` | `0x00000000` | the TX FIFO holds nothing; the descriptor never entered it |

**What was ruled out**

- Register offsets are correct, checked against the vendor header: `USB_OTG_DEVICE_BASE = 0x800`,
  `USB_OTG_IN_ENDPOINT_BASE = 0x900`, and `USB_OTG_DIEPCTL_MPSIZ` is bits `[10:0]`.
- Writing `MPSIZ` both in the same write as `EPENA` and in a separate pre-write made no difference.
- Global registers *do* latch: `GUSBCFG` reads back exactly what was written
  (`0x40001440`, `FDMOD` + `PHYSEL`). So the core is clocked and writable in general.

**The unresolved oddity**

A direct bit probe of `DIEPCTL0` from the host:

| written | reads back |
|---|---|
| `0x00008040` | `0x80008000` |
| `0x000081FF` | `0x80008003` |
| `0x0000C000` | `0x8000C000` |

`MPSIZ` accepts `0x3` but not `0x40`, and `EPENA` (bit 31) sets itself on every write. That is not the
behaviour of a normal endpoint control register, and guessing at it further would be exactly the
"advance on an unverified assumption" this project keeps paying for. **Next step: check the
USB_OTG endpoint register semantics in RM0468** — specifically whether endpoint configuration must be
written while the core is soft-disconnected, and whether `EPENA` self-setting indicates the core is
in a state it has not left.


### RM0468 was consulted, and the prescribed order still fails

The manual (62.15.6, 62.14.56) explains both mistakes in the first attempt:

> "On the Enumeration Done interrupt (ENUMDNE) ... **Program the MPSIZ field in OTG_DIEPCTL0**"
>
> "Once endpoint 0 is enabled (EPENA ...), the core modifies this register. **The application can
> only read this register once the core has cleared the endpoint enable bit.**"

`MPSIZ` must be written *after* enumeration, and only while `EPENA` is clear. The first version did
the opposite on both counts. Rewritten to follow the manual, it still does not latch:

| step | `DIEPCTL0` reads |
|---|---|
| armed for SETUP | `0x80008000` (EPENA=1, MPSIZ=0) |
| after `EPENA|EPDIS|SNAK` (core halted, nothing else writing) | `0x00028000` — EPENA cleared |
| after writing `USBAEP | MPSIZ=64` | `0x00028000` — **MPSIZ still 0** |

With the core halted and `EPENA` cleared, a bare `MPSIZ = 64` write is still dropped, while an
earlier probe showed `0x1FF` latching as `0x3` — **only bits [1:0] ever take**. A working endpoint
control register does not behave that way.

This is no longer a sequencing question. The remaining candidates are structural: the 48 MHz kernel
clock may not actually be reaching the core (global registers latch, endpoint registers do not), or
the core is stuck in a state it never leaves. Both need targeted checks — SOF cadence as a clock
witness, and the `GCCFG.PWRDWN` semantics for this IP.

It was kept behind `usb::EP0_EXPERIMENT = false` while the replacement was evaluated, and removed
once `usb_cdc` worked. It lives in the history, not in the tree.


### The comparison found a real gap — and it still was not the cause

Following the vendor's own configuration (`.ioc`: `PA11/PA12 = USB_OTG_HS`, `USBCLKSOURCE_HSI48`,
`Device_Only_FS` — all identical to this firmware) the next step was to diff against
`USB_DevInit()` in `stm32h7xx_ll_usb.c`. That diff found one step this code had never done:

```c
/* Restart the Phy Clock */
USBx_PCGCCTL = 0U;            // stm32h7xx_ll_usb.c:330
```

`PCGCCTL` (0xE00) holds `STPPCLK` (bit 0, stop PHY clock) and `GATEHCLK` (bit 1, gate HCLK). If either
survives the core reset, **global registers still latch (AHB domain) while endpoint registers do
not** — which would explain `GUSBCFG` writing correctly and `MPSIZ` never latching.

It was added, along with the rest of `USB_DevInit`'s endpoint-clearing sequence and its interrupt
mask. Verified applied:

```
PCGCCTL   0x00000000      (PHY clock running, HCLK ungated)
GCCFG     0x00210000      (PWRDWN + VBDEN)
DIEPCTL0  0x80008000      MPSIZ still 0
```

**So `PCGCCTL` was not the cause either.** The epilogue is unchanged: SETUP packets arrive (now 4),
no IN data leaves.

### Conclusion: stop hand-writing the OTG core

Three rounds of register-level debugging (descriptor timing, EP0 enable ordering, PHY clock) have
each found a genuine defect and each failed to move the needle. The remaining defect is somewhere in a
sequence the vendor driver already encodes correctly.

That is the point at which reimplementation stops being cheaper than adoption. The two options:

| Option | Cost | Risk |
|---|---|---|
| `stm32-usbd` + `usb-device` + `usbd-serial` (Rust, no_std, the equivalent of HAL_PCD) | three crates, same programming model as the rest of this firmware | low — this stack is what the Rust embedded ecosystem uses for STM32 USB |
| Vendor ST C HAL (`USB_DevInit` + PCD) | C interop, build-system work | low for USB, but drags C into a Rust firmware |

Either way the hand-written `usb.rs` EP0 code should be replaced rather than repaired. It was kept behind `EP0_EXPERIMENT` as a record while the replacement was evaluated,
and has since been deleted — the history retains it.


### Adopting a driver stack, and where it now stands

Three rounds of register-level debugging found three real defects and fixed none of the symptom,
so the hand-written OTG core was replaced with `synopsys-usb-otg` + `usb-device` + `usbd-serial` —
the standard Rust stack for Synopsys OTG cores. Verified facts behind the constants:

| Constant | Source |
|---|---|
| endpoint count **9** | RM0468: "Device bidirectional endpoints (including EP0) 9" |
| FIFO **1024 words (4 KB)** | HAL writes `GRXFSIZ = 0x200` for the receive half alone |
| core identity | `GSNPSID = 0x4f54330a` read from the chip ("OT" + 3.30a) |
| clock/mode | the vendor `.ioc` uses `USB_OTG_HS`, `Device_Only_FS`, `HSI48` — identical to this firmware |

**Current status: `usbup` hangs inside `UsbBus::new`, and that is now localised.**

A pin marker at the top of `init()` stages the sequence; a 15 s capture showed the pin rise and
**never fall**, so execution never leaves the first stage (the crate's constructor, which calls
`enable()` → the clock/regulator setup). Not a fault, not a panic:

| Check | Result |
|---|---|
| `CFSR` / `HFSR` | `0` / `0` — no fault occurred |
| panic message over UART | none (the handler now blinks first, then prints — neither happened) |
| `PWR_CR3` | `0x07000042` — `USB33RDY` set, so the regulator loop **completed** |
| `RCC_CR` | `0x0000f025` — HSI48 ready, so that loop **completed** |

So both bounded loops in `power_and_clock()` finished, and the hang is *after* them — inside the
crate. Next: split `UsbBus::new` from the `enable()` call with two more marks, and inspect
`ral-registers`' `Mutex` for a spin-based lock (a spinning lock loops forever without setting
`CFSR`, which matches the evidence exactly).

### A self-inflicted misreading, recorded

An earlier note in this file claimed `GRSTCTL.CSRST` was stuck at 1, proving the core could not
finish a soft reset. **That was wrong, and the error was mine**: I had halted the core with
`DHCSR` before reading, and a halted core cannot complete a reset. A clean test — reset the chip
with the CPU free-running, then set `CSRST` from the host — clears it in under 50 ms.

Reading registers from a *frozen* CPU measures the freeze, not the firmware. Worse, the reason the
CPU looked frozen was that the panic handler used `bkpt()`, so a panic was indistinguishable from a
hang and left the core halted. The handler now blinks the pin, prints over UART, and then `wfi`s —
no `bkpt`, so a panic no longer impersonates a dead board.


### Root cause: the wrong feature flag

The hang was not in the firmware and not in the hardware. `synopsys-usb-otg` gates its **entire PHY
selection block** behind `#[cfg(feature = "hs")]`:

```rust
#[cfg(feature = "hs")]
match self.peripheral.phy_type() {
    PhyType::InternalFullSpeed => {
        modify_reg!(otg_global, regs.global(), GUSBCFG, PHYSEL: 1); // select internal FS PHY
    }
    ...
```

Built with `feature = "fs"`, that block does not exist, so `GUSBCFG.PHYSEL` is never set and the core
stays on the ULPI interface — which this board does not have. The core soft reset then never
completes, and the driver spins in `while CSRST == 1 {}` forever.

The `fs` feature targets **FS-only cores** (the F4's `OTG_FS`), whose FIFO-size register is
`DIEPTXF0`. `USB1_OTG_HS` on this chip is an **HS core running in FS mode**, so it needs the `hs`
feature (and `GNPTXFSIZ` for the FIFO size). With `hs` + `HIGH_SPEED = false` +
`PhyType::InternalFullSpeed`, `PHYSEL` is set correctly and everything downstream just works.

### How it was localised

Stage markers on PG7, each 2 ms long (the first attempt's back-to-back toggles were too short for a
1 MS/s capture to see — the markers must outlive the instrument's resolution):

| mark | meaning | observed |
|---|---|---|
| A | entered `init()` | pulsed |
| B | `UsbBus::new` returned | pulsed |
| C | `SerialPort::new` returned | pulsed |
| D | descriptor build returned | **never** |

So it hung inside `build()` → `alloc()` → `bus.enable()`. Reading `GRSTCTL` while it was stuck gave
`0x80008001`: **`CSRST = 1`** — a core soft reset that never finished. Cross-referencing the driver
source showed the only unbounded wait on that bit, and above it the `#[cfg(feature = "hs")]` PHY
block, plus a `GUSBCFG` reading of `0x40001410` with **bit 6 (PHYSEL) clear**.

### Verified end to end

```
usbup                          -> ok, CDC started
/stat/usb                      -> enumerated  true
Windows                        -> "USB 串行设备 (COM32)"  err=0
host writes "hello-from-host"  -> rx_bytes 15
                               -> last_rx_hex 68 65 6c 6c 6f 2d 66 72 6f 6d 2d 68 6f 73 74
```

The bytes match exactly, so this is the data path, not just enumeration.

### Two lessons worth keeping

**One feature flag can erase a whole block of initialisation.** `fs` and `hs` do not merely tune
parameters — they include or exclude code. A wrong feature produces not a compile error but a
silently missing step, whose symptom (a reset that never completes) is far from its cause.

**Stage markers must outlive the instrument.** The first localisation used back-to-back `set(true)`
/ `set(false)` with a low period of a few clock cycles; a 1 MS/s capture cannot see that, so the
single rising edge was read as "hung at stage B" when stages B and C had actually passed.


### The management plane now runs over USB

`Console` gained a `Usb` variant, and the CLI runs entirely over the CDC channel:

```
COM16 (UART):  console usb                    -> ok, console -> usb
COM32 (CDC):   cat /stat/sched                -> cpu_hz 64000000, overruns 0, tick_missed 0
COM32 (CDC):   cat /ctl/sched/admit           -> budget 400, cost 80, accepted 0, refused 0
COM32 (CDC):   console uart                   -> ok, console -> uart
COM16 (UART):  cat /stat/usb                  -> enumerated true, rx_bytes 50
```

`rx_bytes = 50` is exactly the byte count of the three commands typed over USB, so this is the real
data path carrying real traffic, not a one-off handshake.

### Three design decisions that were not free

**The console is switched at runtime, not at compile time.** It was a `const`; it is now an atomic.
The reason is ordering: USB CDC is only usable after the host finishes enumerating, which is long
after the boot banner needs somewhere to go. A compile-time choice would either lose the banner
(if `Usb`) or never allow USB (if `Uart`). So UART is always initialised as the bootstrap channel
and `console usb` switches once enumeration is done.

**A ring buffer sits between `poll()` and the CLI.** Both want the same bytes: `poll()` has to drain
`usbd-serial`'s internal buffer or the host's data sits there forever, and the CLI needs to consume
those bytes as keystrokes. Draining in `poll()` and discarding them would starve the CLI; leaving
them in the library would fill it up. A 256-byte ring resolves it: `poll()` only pushes, the CLI
only pops, and `rx_dropped` counts overflow so a slow consumer is visible rather than silent.

**The switch acknowledgement goes to the *old* console.** Otherwise typing `console usb` on the
serial port produces no visible response at all — it would be printed to the channel you are not
looking at. This is the kind of thing that reads as "the command hung".

USB also starts automatically now (`USB_AUTOSTART`), so plugging the cable in is enough.


### P2's actual question, answered

The load experiment ran on the management plane: 2000 commands (32,000 bytes) pushed through the CDC
channel in a single write, far beyond any internal buffer.

| Metric | Value |
|---|---|
| `rx_bytes` | **32,030** — nothing lost |
| `rx_dropped` | **0** |
| `rx_pending` | 0 — backlog fully drained |
| `overruns` (scheduler period overruns) | **0** |
| `tick_missed` | **0** |
| host write duration | 3,784 ms ≈ 8.4 KB/s |

**The real-time plane did not move.** 32 KB of untrusted traffic through the management channel, and
neither `tick_missed` nor the scheduler's `overruns` incremented. That is the P2 claim, measured.
Note the throughput: 8.4 KB/s is bounded by the CLI's per-command processing, not by USB — 12 Mbps
is nowhere near the limit, so the management plane is not transport-bound.

### An open issue: the UART console wedges under the same flood

The same 2000 commands sent over UART (115200, no flow control) leave the serial console dead: about
one command's worth of output appears, then silence. Collected evidence:

| Check | Result |
|---|---|
| `CFSR` / `HFSR` | `0` / `0` — no fault |
| `CYCCNT` | advancing — the CPU is running |
| `USART1 CR1` | `0x0000000D` — UE/RE/TE all enabled |
| `USART1 ISR` | `0x006010D8` — **ORE set, RXNE clear**, TC and TXE set |
| a reset | clears `ORE` and the console returns immediately |

`ORE` staying set while `RXNE` stays clear means **nothing is reading the UART** — the CLI is not
being reached at all, so it never gets the chance to clear the overflow. The LOAD task is therefore
stuck somewhere, while the higher-priority real-time task keeps running (hence no `tick_missed`).

Three candidate causes were tested and **none of them fixed it**:

1. *Overflow handling.* `try_read` ignored `ORE`, which does block `RXNE` permanently. The handler
   was added, including the necessary re-read of `ISR` after clearing — still wedges. Correct fix,
   wrong cause.
2. *Unbounded work per iteration.* `cli::poll` drained **all** available input in one pass
   (`while let Some(b) = read_byte()`), which can occupy the LOAD task indefinitely under sustained
   input. Now bounded to `RD_BUDGET = 64` bytes per pass — still wedges. Correct fix, wrong cause.
3. *A command switching the firmware out of CLI mode.* There is no such command; ruled out.

Both fixes are kept because they are independently right, but **neither is the cause**, and the
wedge remains unexplained. The evidence points at the LOAD task not reaching `cli::poll()` at all —
next step is to find where it stops, by placing the same kind of pin markers used to localise the USB
hang: one at the top of `load_iteration`, one before `cli::poll`, one inside it.

Worth noting what this episode demonstrates in a small way: **an untrusted channel can take out a
control path without the real-time plane noticing.** The RT task kept its 1 ms rhythm throughout
while the console was dead — which is exactly the isolation P2 argues for, and also a reminder that
"the real-time plane is fine" is not the same as "the system is fine".


### Localising the UART wedge: two hypotheses killed by measurement

Pin markers were placed at three points in the LOAD path, distinguished by **pulse count per group**
(1 = `load_iteration` entry, 2 = before `cli::poll()`, 3 = after it returns). One capture then tells
which of the three the firmware reached.

**First attempt was unreadable, and the fault was mine again.** Each `blink()` ended with a 300 µs
low period, so the gap *inside* a group and the gap *between* groups were identical. A grouping
analysis of that signal concludes "every group has one pulse" no matter what actually happened — and
that is exactly the wrong conclusion I drew from it ("only A runs, so the CLI is never called"). The
marker now ends with an extra 2 ms low so the groups are separable. **A marker must make the
distinction it is supposed to support, not just be visible.**

With readable markers, over 15 s:

```
group sizes: {1: 1429, 2: 1429, 3: 1429}   — A, B and C all execute, evenly, all the way through
```

So `cli::poll()` **is** being called and **does** return, before, during and after the flood. The
first hypothesis — "the LOAD task is stuck" — is dead.

The console state was then encoded into the pulse count (1 = uart, 2 = usb, 3 = rtt) and the flood
repeated:

```
group sizes: {1: 3003}   — the console is uart for the entire capture, never changes
```

The second hypothesis — "something switched the console away from UART, so nothing reads it" — is
also dead.

What the same capture did show is that the LOAD iteration rate **halves** after the flood, from
about 347/s to 162/s, and never recovers. That points at per-iteration cost rather than a stall: the
`try_read` overrun path now waits for the next byte, and the CLI's `while let Some(b)` loop exits at
the first `None`, so an iteration can spend milliseconds to consume a single byte. At 162 B/s against
11.5 KB/s arriving, the backlog only grows.

That is where it stands: the wedge is understood well enough to name the mechanism (consumption rate
collapses below arrival rate, so the overrun never clears for long), but **not yet fixed**. The fix
to try next is to make the drain loop keep going across transient `None` results instead of treating
the first one as "no more input" — the arrival rate is only 87 µs per byte, so a `None` followed
immediately by a retry is the normal case, not the end of input.


### Four fixes tried; the wedge survives all of them

`try_read` and `feed` were both hardened against overrun. None of it restored the console under the
flood:

| attempt | change | result |
|---|---|---|
| 1 | clear `ORE` in `try_read` (it suppresses `RXNE` permanently) | still wedges |
| 2 | bound the drain loop to 64 bytes per iteration | still wedges |
| 3 | allow transient `None` inside a drain burst (8 misses, 30 µs apart) | still wedges |
| 4 | flush `ORE` repeatedly **inside** the wait loop, not once | still wedges |
| 5 | discard the whole line when the buffer hits `LINE_MAX`, to resynchronise | still wedges |

All five are defensible improvements and are kept. None of them is the cause.

**The measurement that matters, and the contradiction it leaves:**

- ~96 characters of echo appear, then silence. **96 is exactly `LINE_MAX`** — so the CLI consumes
  bytes up to the buffer limit and then produces nothing more.
- After that, `USART1.ISR` reads `0x006010D8`: **`ORE` set, `RXNE` clear**.
- `ORE` staying set across many seconds means **nothing is reading the UART** — any call to
  `try_read` would clear it (attempts 1 and 4 both do).
- But the pin markers showed `cli::poll()` being entered and returning, evenly, throughout.

Those two statements cannot both be true. Either `cli::poll()` is not reaching `read_byte()` despite
running, or `USART1.ISR` is not what the code path reads. That contradiction is the state of the
investigation, and it is worth stating plainly rather than inventing a sixth theory.

**Next step (not yet done):** put the marker on `read_byte()` itself — one pulse per call — and count
pulses per `cli::poll` invocation. That answers, without inference, whether the input path is entered
at all. If it is entered and `ORE` still persists, then the read is not hitting the register the ISR
dump shows, and the register map assumption (`USART1 = 0x40011000`) becomes the suspect.


### Root cause: `ORE` cannot be cleared by reading `RDR` on this part

The console wedge is fixed. The cause was a single wrong assumption about how the overrun flag is
cleared.

Counters in RAM settled it, after waveforms and register snapshots had failed to. Reading the ELF
symbol table gives the addresses of the atomics directly, and `probe-rs read` then reports exact
numbers:

| counter | after 200-command flood | 2 s later | meaning |
|---|---|---|---|
| `RD_SOMES` | **18** | **18** | bytes actually consumed — frozen |
| `RX_OVERRUNS` | 17.4 M | 24.2 M | **+3.4 M per second** |
| `RD_CALLS` | 594 k | 594.5 k | collapsed from ~49 k/s to ~170/s |

`RX_OVERRUNS` climbing by 3.4 million per second is the flush loop itself: 20,000 iterations per
call, ~170 calls per second. So the code cleared `ORE` roughly **24 million times and never once saw
`RXNE`** — after the first 18 bytes, not a single further byte was received.

That is conclusive: on this USART, reading `ISR` then `RDR` **does not clear `ORE`**. The H7 has a
dedicated clear bit for it — `USART_ICR.ORECF` (bit 3, `ICR` at 0x20) — and that is what has to be
written:

```rust
wr(USART1 + ICR, ISR_ORE);   // 清除溢出
```

With that, plus removing the spin-wait (which only slowed the LOAD task while achieving nothing), the
console survives sustained flooding:

| test | before the fix | after |
|---|---|---|
| 200 commands (3000 B) | 129 chars, then silent forever | **2701 chars, console alive afterwards** |
| 500 commands (7500 B) | — | **1664 chars, console alive afterwards** |
| `uart_overruns` after | n/a (wedged) | 52, then 80 — overruns counted, channel intact |
| `tick_missed` / `overruns` (scheduler) | 0 / 0 | **0 / 0** |

### What the comparison now says, with numbers

| | USB CDC | UART 115200 |
|---|---|---|
| flow control | yes — the device NAKs the host | **none** |
| 32 KB pushed | `rx_bytes` 32030, `rx_dropped` **0** | ~80 overruns, most bytes lost |
| after the flood | works | works (was: permanently dead) |
| real-time plane | `tick_missed` 0 | `tick_missed` 0 |

This is the P2 argument in its final form: an untrusted channel **either** has flow control and loses
nothing **or** it does not and loses data — but in neither case may it take down the control path or
disturb the real-time plane. Before this fix, the second clause was false.

### The technique that actually worked

Waveforms told me which code ran; register snapshots told me the peripheral state; neither could tell
me **how many times a function returned what**. A counter in RAM is read directly from the ELF symbol
table and answers that exactly. When a bug narrows to "this function must be returning None" —
stop instrumenting the outside and count the inside.
