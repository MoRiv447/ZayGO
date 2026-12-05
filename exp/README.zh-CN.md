# 实验 01：抢占式调度器的干扰量化

> 中文版。 [English version](README.md)

在写完整内核之前，用一个最小可运行的抢占式调度器测出：
**低优先级负载会把高优先级任务的调度延迟拖到多少？**

这个数字会直接决定架构里「带宽限制」是必需机制还是可选优化。

## 为什么自己写调度器

用 FreeRTOS / Zephyr 测出来的数字是**那个内核的**干扰量，
换一个内核就不成立。只有自研的最小实现才能把干扰归因清楚。

本实现刻意只保留三样东西：两个固定优先级、SysTick 1kHz 抢占、PendSV 上下文切换。
没有时间片、没有阻塞原语、没有内存管理。

## 硬件与工具

| 项 | 要求 |
|---|---|
| 开发板 | STM32H723 核心板 |
| 调试器 | **DAPLink（CMSIS-DAP）或 ST-Link 均可**，能跑 probe-rs 即可 |
| 软件 | Rust ≥ 1.88（需要 `#[unsafe(naked)]`）、probe-rs、`thumbv7em-none-eabihf` 目标 |

**不需要屏幕、不需要 USB、不需要串口线。** 输出走 RTT，也就是烧录用的那根 SWD 线。

### 探针接线（DAPLink / ST-Link 通用，4 根必需 + 1 根建议）

| 探针 | → | H723 | 说明 |
|---|---|---|---|
| **VTref** | → | **3.3V** | **必须接**。只做电平参考，不供电。悬空会报 `No target connected` |
| SWDIO | ↔ | PA13 | 双向 |
| SWCLK | → | PA14 | |
| GND | ↔ | GND | 共地 |
| nRESET | → | NRST | 建议接，保证烧完能自动复位运行 |

**不要双供电**：核心板已有独立电源时，VTref 只接 3.3V 做检测，
不要再把探针的 3.3V 当电源灌进去（会电流倒灌）。

**RTT 不需要 SWO 引脚** —— RTT 是通过 SWD 读目标内存实现的，
廉价 DAPLink 没有 SWO 也能用。

### 探针排障

| 现象 | 原因 |
|---|---|
| `probe-rs list` 为空 | VTref 没接，或 GND 没共地 |
| `No target connected` | VTref 悬空 / 目标未上电 |
| `multiple probes found` | 同时插了多个探针，需加 `--probe` |
| `parity error` / 连接不稳 | SWD 时钟太快，加 `--speed 1000` |
| 能烧录但看不到 RTT 输出 | `--chip` 型号错，导致 RTT 控制块地址找错 |

### 常见探针 VID:PID

| 探针 | 参数 |
|---|---|
| DAPLink（ARM mbed 官方） | `0d28:0204` |
| ST-Link V2 | `0483:3748` |
| ST-Link V2-1 / V3 | `0483:374b` / `0483:374e` |

用 `probe-rs list` 看到实际值最准。

## 一次性准备

```bash
rustup target add thumbv7em-none-eabihf
cargo install probe-rs-tools
```

**确认芯片型号**（`.cargo/config.toml` 里的 runner 行）：

```bash
probe-rs chip list | grep -i h723
```

常见：
- `STM32H723ZGTx` — 正点原子 H723 核心板多为 ZGT6
- `STM32H723VGTx` — LQFP100 封装

把 `.cargo/config.toml` 里的 `--chip STM32H723ZGTx` 改成实际型号。**改错的表现是烧录时找不到芯片或内存映射错乱。**

## 跑实验

```bash
# 1. 基线（必须最先跑）
#    把 src/main.rs 的 MODE 改成 load::Mode::Idle
cargo run --release > out-idle.csv

# 2. 满载 CPU
#    MODE 改成 load::Mode::Spin
cargo run --release > out-spin.csv

# 3. 模拟 Web
#    MODE 改成 load::Mode::Web
cargo run --release > out-web.csv

# 分析
python analysis/parse.py out-idle.csv
```

采样满 8192 条（约 8.2 秒）后自动停 SysTick、打印全部样本、停机。

## 代码结构

| 文件 | 职责 |
|---|---|
| `src/context.rs` | **naked 上下文切换**。PendSV 的 9 条汇编，无编译器插入 |
| `src/sched.rs` | 双优先级调度器、SysTick 释放逻辑、中断优先级配置 |
| `src/time.rs` | DWT CYCCNT 封装 |
| `src/load.rs` | 三种负载生成器（Idle / Spin / Web） |
| `src/measure.rs` | 采样缓冲与 CSV 输出 |
| `src/main.rs` | 入口，**改 `MODE` 常量切换实验点** |

## 关键设计决定（每条都有理由）

### 1. 运行在复位默认的 64MHz HSI，不配 PLL

PLL 配错会直接挂死且没有任何输出，调试成本极高。而本实验测的是**相对差异**
（有负载 vs 无负载），64MHz 还是 550MHz 不改变结论方向。

若后续要绝对数字，再补 PLL 配置，并同步修改 `time::CPU_HZ`。

### 2. 全程不用 FPU

一旦某个任务用了浮点指令，硬件会做 lazy stacking，异常帧多出 S0-S15 + FPSCR，
`EXC_RETURN` 要从 `0xFFFFFFFD` 改成 `0xFFFFFFE9`，栈布局全部要重算。
为了让上下文切换的假设保持简单，本固件只用整数运算。

### 3. 核心指标是 `t_start - t_release`，不是执行时间

执行时间只说明「任务跑了多久」，完全看不出「它被拖了多久」。
这是测实时性最常见的错误 —— 数字很漂亮，系统其实已经超期了。

### 4. PendSV 优先级必须最低

`SHPR3` 的 bit23-16 设为 0xFF。复位后所有异常优先级都是 0（最高），
不显式改的话上下文切换可能打断中断处理，任务栈会被踩。

### 5. 恢复点紧贴时间戳

`rt_task` 的循环体从 `yield_now()` 开始，所以任务恢复后的第一条指令就是读 `now()`。
任何夹在中间的判断（`while !released`）都会计入测量误差。

## 已验证（2026-11-21）

- `cargo build --release` 通过（rustc 1.97.1）
- PendSV 反汇编确认 **9 条指令，无编译器插入的序言/尾声**：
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
- 向量表偏移 0x38 → `0x08000459`（PendSV）、0x3C → `0x08000477`（SysTick）
- 初始 SP = `0x24050000`（RAM 末尾），`.bss` 74KB / 320KB
- **上板跑通：三个模式各 8192 样本全部采集成功，overruns=0**

### 实测结果（64 MHz，未配 PLL，未开 cache）

| 模式 | p50 | p99.9 | max（稳态） | mean |
|---|---|---|---|---|
| Idle | 229 cyc / 3.58 µs | 234 | 234 | 231.5 |
| Spin | 226 cyc / 3.53 µs | 226 | 235 | 226.0 |
| Web | 234 cyc / 3.66 µs | 234 | 234 | 232.3 |

- **负载类型几乎不影响调度延迟**（差异 ≤ 2.8%）
- **p50 = p99.9 = max，零长尾**
- 首次调度 415–431 周期是冷启动伪影（I-Cache 空），已从统计中排除
- 周期抖动峰峰值约 220 周期 = 3.5 µs

判读与实验局限见 `docs/EXPERIMENT-01.md` 第七节。

## 上板踩过的四个坑（都会静默失败，值得记住）

### 坑 1：SHPR3 位段写反 → 首次中断即 HardFault

`SHPR3`（`0xE000ED20`）的布局：

| 位段 | 异常 |
|---|---|
| `bits[23:16]` | **PendSV**（异常 14） |
| `bits[31:24]` | **SysTick**（异常 15） |

写反的后果不是"性能略差"，而是**直接崩**：

1. `yield_now()` 在 SysTick 里置 PendSV pending
2. PendSV 优先级变成最高 → **立刻抢占 SysTick**，形成嵌套异常
3. 入栈的是 Handler 模式现场（在 MSP 上），而 naked 处理器只按 **PSP** 保存 r4-r11
4. 现场全错 → `bx lr` 拿到 `0xFFFFFFF1`（返回 Handler 模式）→ **INVPC**

**识别指纹**：保存的上下文第一个字是 `0xFFFFFFF1` 而非 `0xFFFFFFFD`，
且保存的 `r7` 紧贴 MSP 顶（`0x2404FFB8` 一类地址）。

**取证路径**：读 `CFSR`（`0xE000ED28`）→ UFSR bit2 = INVPC；
再读 `SHPR3` 看实际优先级；最后 dump 任务保存的完整上下文。

### 坑 2：`wfi` 会让 SWD 调试口失联

`DBGMCU_CR.DBG_SLEEP`（bit 0）复位默认 0，核心一进 WFI 调试时钟就停：

```
WARN  Could not clear all hardware breakpoints: ... FAULT response
Error: An ARM specific error occurred.
```

随后连 `probe-rs read` 都读不到，必须 `probe-rs reset --connect-under-reset` 才能恢复。

已尝试置位 `DBGMCU_CR`（`0x5C001004` |= 1），**未能解决**，原因待查
（可能是 H7 的 D3 域调试时钟另有开关）。

⇒ Idle 模式改用 8×nop 空转。附带好处：排除 WFI 唤醒延迟，三种模式同口径可比。

> **DBGMCU 基址**：H7 是 `0x5C001000`，**不是** F4/F7 的 `0xE0042000`
> （后者在这块芯片上读出全 0）。

### 坑 3：RTT 默认模式静默丢包

`rtt_init_print!()` 默认是 **`NoBlockSkip`** —— 主机搬不过来就丢。
实测 8192 条样本只出来约 5690 条，**且没有任何报错**。

修法：`rtt_init_print!(rtt_target::ChannelMode::BlockIfFull, 4096)`

- 宏的形参是 `$mode:path`，不能只写 `BlockIfFull`
- 阻塞只发生在采样结束后的输出阶段，不污染测量值

### 坑 4：probe-rs 给 RTT 输出加时间戳前缀

实际输出是 `21:01:17.115: 0,431,0`，不是 `0,431,0`。
`parse.py` 必须先用正则剥掉 `^\d{2}:\d{2}:\d{2}\.\d+:\s*`，
否则 `int()` 全部抛异常、样本被当噪声静默跳过。


## 首次上板排查清单

| 现象 | 最可能的原因 |
|---|---|
| 完全无输出 | RTT 控制块没被探测到；确认 `--chip` 正确、`cargo run` 走的是 probe-rs |
| 有启动信息但无样本 | SysTick 没使能，或 `SHPR3` 优先级没设对导致 PendSV 不触发 |
| 立刻 HardFault | 栈顶未 8 字节对齐；或 `EXC_RETURN` 用错（用了 0xFFFFFFE9） |
| 样本全是 0 | `DEMCR.TRCENA` 没置位，CYCCNT 不计数 |
| 样本数远少于 8192 | 发生 overrun，看输出里的 `overruns=` 计数 |

## 这个实验不回答什么

- **不测内存隔离的正确性**：MPU 分区要靠故障注入测，不是时序测量。
- **不测 WCET 的 sound 性**：DWT 测的是执行时间分布，不是最坏情况上界。
- **不测总线竞争的真实影响**：`Web` 模式是软件模拟，不等于真实 SPI/网口流量。
- **不测调度器不变式**：那是 Verus 的活。
- **单核结论**：多核下 cache/bus 争用模型不同。

## 下一步

跑完三个模式后，把三份 CSV 的 `max` 摆在一起：

| 结果 | 架构含义 |
|---|---|
| 无限制干扰 < 周期 1% | 带宽限制降级为防御性措施，重心转向准入控制 |
| 无限制干扰 > 周期 10% | 带宽限制升为架构基石，`budget` 字段必须编译期校验 |
| 介于两者之间 | 需要按临界性分级：实时面独占、管理面共享、插件面受限 |

---

## P1：串口 CLI 与设备 API

Plan 9 风格命名、非阻塞语义、不用分配器。

### 设备

| 路径 | 权限 | 行为 |
|---|---|---|
| `/stat/sched` | 读 | `cpu_hz`、`overruns`、`tick_missed`、`samples` |
| `/stat/measure` | 读 | 缓冲填充、档位数、每档样本数 |
| `/stat/crit` | 读 | 运行期实测的中断屏蔽预算 |
| `/dev/log` | 读写 | 8 行环形日志；**满了丢最旧的，永不阻塞** |
| `/dev/led` | 写 | 板载蓝灯 PG7；`on` / `off` / `toggle` |

### 命令

```
ls
cat <path>
echo <text> > <path>
help
```

读处理器返回 `Result<(), ()>`，`Err` 打印 `(not ready)` 而不是假装成功。
这就是计划里的非阻塞规则 —— 用类型签名表达，而不是写一句注释。

### CLI 跑在哪里

**LOAD 任务里**，也就是最低优先级，这是刻意的。控制台属于不可信负载：
它慢、可能阻塞在 I/O 上，而且绝不能碰到实时面。

实测：15 条脚本命令连续执行期间，`overruns = 0`、`tick_missed = 0`。实时任务毫无察觉。

### 控制台是可替换的抽象，而且两个后端现在都验证过了

`cli::out()` 通过 `Console` 枚举输出，两个后端：`Rtt` 与 `Uart`。

这份文档早先写过"UART 未上机验证，因为手上没有 USB-TTL"。**那句话是错的。**
桌上这颗 DAPLink 探针自带 USB 转串口，在 Windows 里是这样的：

```
USB 串行设备 (COM16)   USB\VID_0D28&PID_0204&MI_00
```

和调试探针同一个 VID/PID（`0d28:0204`），只是不同接口。所以串口一直都在，
只是那个假设从来没被查过。PA9/PA10 接上后，`COM16` 就是 USART1，115200 8N1。

真跑起来只暴露了两个缺陷：

1. **`uart::init()` 从来没被调用。** 驱动写好了、也挂进了模块树，但没有任何地方调用它，
   端口一直是哑的。于是"整套设备树"是通过 RTT 验证的，而真正的控制台通路从未初始化过。
2. **`
` 之前不带 `
`。** `cli::UartWriter` 直接调 `uart::write_byte`，
   绕过了 `uart::Writer` 里的 CRLF 展开。终端于是只下移、不回行首。

修完之后的字节级检查（`help`，292 字节）：

```
68 65 6c 70 0d 0a ... e8 af b4 e6 98 8e 0d 0a 0d 0a e6 89 80 ...
h  e  l  p  CR LF     说   明              CR LF CR LF  所
```

UTF-8 与 CRLF 都正确，段落之间的空行也在。

下面这段回放是板子上的真实输出：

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

`/dev/led` 的写入对着硬件核过：`on` 再 `toggle` 之后，`GPIOG.ODR` 的 bit7 读回 0。
命令确实动了引脚。

### 刻意没做的部分

计划里的 `/dev/actuator/*/ctl` 与 `/ctl/sched/admit` **没有实现**。
"每次写入都是一个提交请求、由实时面执行后异步确认"正是 P1 的核心，
用一次直接的 `ODR` 写入去冒充它，比不做更糟。
`/dev/led` 对自己的定位是诚实的：它是状态指示灯，不是带控制环的执行器。

### P1 存在的理由：提交请求

`/dev/actuator/led/ctl` **不会**去写引脚。一次写入只是入队，然后立刻返回：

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

引脚是在之后、由**实时任务**在它下一个周期的开头改的：

```rust
// sched::rt_task，时间戳记录之后
crate::ctl::apply_pending();
```

放在时间戳之后，是为了让 `apply_pending` 的开销不污染延迟测量，同时仍算作该周期的工作。

### 一个可以被检验的承诺

"在下一个控制周期生效"是一个可测量的陈述，所以就去测它。一组提交跑下来：

| 指标 | 值 |
|---|---|
| `last_latency` | 2145 / 25486 周期 |
| `max_latency` | **46014 周期** |
| 控制周期 | 64000 周期 |

**提交到生效的延迟从未超过一个周期。** 这就是那个保证 —— 用数字表达，而不是一句话。

### 代价是记账的

入队必须是一段临界区：消费者是实时任务，会在任意指令处抢占生产者。
这段屏蔽代价和其他所有临界区一样被申报：

```
$ cat /stat/crit
site                   budget   observed     viol
sample_ring_push          120         50        0
ctl_submit                200         34        0
sweep_mask_stimulus     97000          0        0
```

实测 34 周期，申报 200。"提交一个请求"这个便利不是免费的，
价格就摆在同一张表里。

### 背压是丢弃，不是等待

队列满时 `submit` 返回 `None`，CLI 如实告知：

```
err: 队列已满，请求被丢弃（不阻塞，这是有意的）
```

让不可信调用方阻塞，等于允许它拖住实时面 —— 这是本设计唯一不能接受的结果。
丢一条请求是更便宜的失败，而且 `dropped` 是个计数器，所以"丢过"这件事是可见的，不是静默的。

### `/dev/led` 仍然保留，是故意的

它立即在调用者上下文里写 PG7，绕过队列。留作**对照组** —— 旧的、不安全的方式。
`ls` 给它标了 `直接写 PG7，绕过实时面（对照用）`，免得有人顺手就用。

---

## 外部时序证据（逻辑分析仪）

上面所有结论用的都是 **CYCCNT** —— 用固件自己的时钟证明固件自己守时，这是循环论证。
把 PG7 接到逻辑分析仪上，就得到一个**独立时基**。

### 方法

`src/pin.rs` 驱动 PG7（板载蓝灯，同时引到排针）。实时任务在入口翻转它，每控制周期一次：

```rust
if crate::PIN_TRACE_RT {
    crate::pin::toggle();
}
```

用翻转而不是窄脉冲：几周期的窄脉冲在任何实用采样率下都会落到采样点之间而看不见；
而只要采样率远高于事件频率，边沿位置就是准确的。于是相邻边沿间隔就是控制周期，
它的变化就是抖动 —— 两者都不依赖固件的自述。

采集：`sigrok-cli -d fx2lafw --config samplerate=1m --time 2s -C D0 -o cap.vcd`，
由 `.tmp/vcd_edges.py` 解析（VCD 把时间戳和电平变化写在同一行 —— `#1217 0!` ——
第一版解析器就栽在这里）。

### 结果

| | A：空闲 | B：饱和 |
|---|---|---|
| 采集期间串口命令 | 0 | **2.6 秒内 2262 条（约 870 条/秒）** |
| 边沿数 | 1997 | 2996 |
| 间隔 min | 1000 µs | **1000 µs** |
| 间隔 p50 | 1001 µs | **1001 µs** |
| 间隔 p99 | 1002 µs | **1002 µs** |
| 间隔 max | 1002 µs | **1002 µs** |
| 极差 | 2 µs | **2 µs** |
| 超 1010 µs 的个数 | 0 | **0** |

两列完全一致。在约每秒 870 条命令下 —— 远超任何交互式使用 ——
控制周期没有任何超出同样 ±1 µs 的变化。

### 这证明了什么、没证明什么

**证明**：控制周期稳定在 ±1 µs 以内，且不被控制台负载扰动。
这是外部观测，不是自报，证据等级高于前面各节的所有结论。

**没证明**：绝对精度。实测周期 1001 µs 而标称 1000 µs（+0.1%），
而分析仪自己的采样时钟就有这个量级的误差。**相对**结论（加负载无变化）可信；
绝对数字则带着仪器容差。把 1001 µs 当成"真实周期"引用，是过度解读。

### 一项没做完的检查

第二通道本应接 PA9（USART1 TX），用来对着线验证波特率。
但在发送 1015 条命令的整段采集里，它**只记录到 1 个边沿** ——
说明那根线没接在 PA9 上，波特率因此**没有**被仪器验证过。
它目前的验证程度只到"终端能正确解码"这个较弱的层级。


### 准入控制：队列之前的第一道关

队列满丢弃是**最后一道**防线 —— 请求已经进了队列结构，才发现装不下。
准入控制是**第一道**：实时面声明"每个周期我最多愿意花多少时间受理"，不可信侧必须装进这个预算。
被拒的请求根本到不了队列。

```rust
// 实时任务，每个周期开头
crate::admit::begin_period();      // 充值

// 不可信侧，碰队列之前
if !crate::admit::admit() { return None; }
```

**只有实时任务可以充值。** 如果调用方能自己充值，准入控制就是装饰品。

### 预算以周期计，代价是申报的

默认每周期 400 周期 —— 5 条，约占 64000 周期周期的 0.6%：

```
budget          400 cycles/period
cost_per_submit 80 cycles
spent_now       0 cycles
accepted        5
refused         3
```

用周期而不是条数是有意的：预算直接对应"实时面被占用了多少时间"，
消息大小一变，预算不会悄悄失效。

### 拒绝是被验证过的

一个永远不拒绝的限流器等于没测过，所以把预算特意调小，并对着算式核对：

| 预算 | 代价 | burst | 理论受理 | 实测 |
|---|---|---|---|---|
| 400 | 80 | 8 | ⌊400/80⌋ = 5 | **受理 5、拒绝 3** |
| 160 | 80 | 6 | ⌊160/80⌋ = 2 | **受理 2、拒绝 4** |

`burst <n>` 正是为这个存在的：从终端发命令是秒级的，每条都落在不同周期、
每次都能拿到新预算 —— **拒绝根本触发不了**。
必须在**一个周期内**把预算打满，才看得见拒绝。

### 一个被抓住的"说谎的申报"

`SUBMIT_COST_CYCLES` 原本是 40，依据是临界区实测 34 周期。
加入准入判断之后，`/stat/crit` 报出 **66**：

```
site                   budget   observed     viol
ctl_submit                200         66        0
```

申报值掉到了实测值**之下** —— 也就是预算算式少算了 40%。改为 80，
并把默认预算等比放大到 400，保持每周期仍是 5 条。

这正是"申报代价 + 独立实测"的意义：申报是一个主张，`/stat/crit` 是核对，
两者不一致时，错的是主张。


### P2 的介质：USB CDC 取代以太网

这块板没有以太网（见硬件笔记：无 PHY、无 RJ45），而学校里也拉不了网线。USB 可以：
Type-C 直连 `PA11`/`PA12`，芯片内置 FS PHY，主机侧直接变成一个 COM 口。
12Mbps 比 100BASE-TX 慢一个数量级，但 P2 要证的是
**不可信管理面不能干扰实时面**，不是搬字节。链路慢一点，背压反而更容易压出来。

**Stage 1（已完成）：设备上总线了。** 还没有描述符。

| 寄存器 | 值 | 含义 |
|---|---|---|
| `PWR_CR3` | `0x07000042` | `USB33DEN` + `USBREGEN` + **`USB33RDY`** |
| `RCC_CR` | `0x0000f025` | HSI48 **已起振且就绪** |
| `RCC_D2CCIP2R` | `0x00300000` | `USBSEL = 0b11` → HSI48 |
| `GUSBCFG` | `0x40001440` | `FDMOD` + `PHYSEL`（FS 串行 PHY） |
| `GOTGCTL` | `0x030d0000` | `BSESVLD` —— **VBUS 有效，主机在位** |
| `DSTS` | `0x00410803` | 以 **全速** 枚举，随后 `SUSPST = 1` |

连接刚完成时 `GINTSTS` 出现过 `ENUMDNE`（枚举完成），且第一次 `DSTS` 快照是 `0x00000002`（未挂起）。
也就是说主机**复位并枚举了我们，随后把端口挂起了** —— 因为每一个控制请求都没人应答。

这正是 Stage 1 的预期结果：一个有上拉、但没有描述符的设备，主机最终就是这个反应。
这也是 Stage 2 存在的理由。

### 为什么分阶段而不是一次写完

一个永远枚举不上的 USB 设备几乎没有现象 —— 就是"没反应"。
一次把整栈写完，就会把描述符 bug、EP0 状态机 bug、FIFO bug 叠成一个毫无信息的失败。
Stage 1 先把电气与时钟链（稳压器、HSI48、USBSEL、内核复位、连接）钉死，
之后任何失败就只可能出在描述符或控制通路上。

有一个坑值得点名：**`PWR_CR3.USB33DEN`**。不打开内部 USB 稳压器，PHY 就没有供电，
总线上什么都看不到 —— 这个现象和"代码根本没跑"完全无法区分。
所以它是 Stage 1 做的第一件事，而且等 `USB33RDY`，不靠假设。

### Stage 2 尝试：EP0 锁不住包长

Stage 2 写完了 —— 描述符、EP0 控制传输、`SET_ADDRESS`、`SET_CONFIGURATION`。
它走到的程度足以证明几件事，然后停在一个需要查参考手册才能定论的行为上。已**回退**，
仓库里只保留 Stage 1。

**它证明了的**

| 观察 | 含义 |
|---|---|
| Windows 报「未知 USB 设备(设备描述符请求失败)」`err = 43` | 设备在总线上，主机在和它通信 |
| `setups = 3`、`last_req bmReq=0x80 bRequest=0x06`、`last_wLength = 64` | SETUP 包确实到达并被正确解析 —— 主机在要设备描述符 |
| `DIEPTSIZ0 = 0x00080012` | 18 字节的传输臂得是对的（XFRSIZ=18、PKTCNT=1） |

**它停在哪**

| 寄存器 | 值 | 问题 |
|---|---|---|
| `DIEPCTL0` | `0x80008000` | `EPENA` 与 `USBAEP` 已置，但 **`MPSIZ = 0`** —— 端点宽度 0，什么都发不出去 |
| `DTXFSTS0` | `0x00000000` | 发送 FIFO 里什么都没有；描述符从未进去 |

**已排除的**

- 偏移没错，对着厂商头文件核过：`USB_OTG_DEVICE_BASE = 0x800`、
  `USB_OTG_IN_ENDPOINT_BASE = 0x900`、`USB_OTG_DIEPCTL_MPSIZ` 是 `[10:0]`。
- `MPSIZ` 与 `EPENA` 同一次写、还是先单独写，结果一样。
- 全局寄存器**是**能锁住的：`GUSBCFG` 读回的就是写进去的值（`0x40001440`，`FDMOD`+`PHYSEL`）。
  所以内核有时钟、也不是完全不可写。

**还没解释清的怪现象**

从主机侧直接对 `DIEPCTL0` 做位探测：

| 写入 | 读回 |
|---|---|
| `0x00008040` | `0x80008000` |
| `0x000081FF` | `0x80008003` |
| `0x0000C000` | `0x8000C000` |

`MPSIZ` 接受 `0x3` 却不接受 `0x40`，而 `EPENA`（bit31）每次写入都会自己置上。
这不像一个正常端点控制寄存器的行为。继续猜下去，正是这个项目反复付代价的那种
「基于未验证假设往前推」。**下一步：查 RM0468 里 USB_OTG 端点寄存器的语义** ——
特别是端点配置是否必须在软断开状态下写入，以及 `EPENA` 自置是否意味着核心卡在某个状态里。


### 查了 RM0468，按手册顺序重写后仍然失败

手册（62.15.6、62.14.56）恰好点出了第一版的两个错误：

> "On the Enumeration Done interrupt (ENUMDNE) ... **Program the MPSIZ field in OTG_DIEPCTL0**"
>
> "Once endpoint 0 is enabled (EPENA ...), the core modifies this register. **The application can
> only read this register once the core has cleared the endpoint enable bit.**"

也就是说：`MPSIZ` 必须在枚举**之后**写，而且只能在 `EPENA` 已清时写。第一版两条都反着做。
按手册重写后仍然锁不进去：

| 步骤 | `DIEPCTL0` 读回 |
|---|---|
| 臂好收 SETUP | `0x80008000`（EPENA=1、MPSIZ=0） |
| 写 `EPENA\|EPDIS\|SNAK`（核已 halt，没有别人在写） | `0x00028000` —— EPENA 清掉了 |
| 再写 `USBAEP \| MPSIZ=64` | `0x00028000` —— **MPSIZ 仍是 0** |

核停住、EPENA 已清、单独写 `MPSIZ=64`，依然被丢弃；而更早的位探测里 `0x1FF` 只锁进 `0x3` ——
**只有 bit[1:0] 接受写入**。正常的端点控制寄存器不会这样。

这已经不是时序问题。剩下的候选是结构性的：48MHz 内核时钟可能并没真正到核
（全局寄存器能锁、端点寄存器不能），或者核卡在一个不会退出的状态里。
两者都需要针对性验证 —— 用 SOF 频率作为时钟见证，以及确认这个 IP 的 `GCCFG.PWRDWN` 语义。

代码保留在 `usb::EP0_EXPERIMENT = false` 后面，出厂路径仍是已验证的 Stage 1。
保留是为了下次接着查，不是因为它能跑。


### 对照确实找出一个真实缺口 —— 但它仍不是病因

按厂商自己的配置对照（`.ioc`：`PA11/PA12 = USB_OTG_HS`、`USBCLKSOURCE_HSI48`、`Device_Only_FS`
—— 与本固件完全一致），下一步是与 `stm32h7xx_ll_usb.c` 里的 `USB_DevInit()` 逐段比。
比出了一处本代码从未做过的步骤：

```c
/* Restart the Phy Clock */
USBx_PCGCCTL = 0U;            // stm32h7xx_ll_usb.c:330
```

`PCGCCTL`（0xE00）里有 `STPPCLK`（bit0，停 PHY 时钟）和 `GATEHCLK`（bit1，门控 HCLK）。
这两个位若在内核复位后仍然置着，就会出现**全局寄存器照常锁存（AHB 域）、端点寄存器却写不进**
的现象 —— 正好对应 `GUSBCFG` 写得进、`MPSIZ` 锁不住。

已补上，同时补齐了 `USB_DevInit` 的端点清理序列与中断屏蔽。确认生效：

```
PCGCCTL   0x00000000      PHY 时钟已恢复、HCLK 未门控
GCCFG     0x00210000      PWRDWN + VBDEN
DIEPCTL0  0x80008000      MPSIZ 仍是 0
```

**所以 `PCGCCTL` 也不是病因。** 结局没变：SETUP 收得到（现在 4 个），IN 数据发不出去。

### 结论：不再手写 OTG 内核

三轮寄存器级排查（描述符时机、EP0 使能顺序、PHY 时钟）每一轮都找出了真实缺陷，
每一轮都没能让指针动起来。剩下的缺陷藏在某个厂商驱动已经写对了的序列里。

到了这一步，"重写"已经不比"采用"便宜了。两个选项：

| 方案 | 代价 | 风险 |
|---|---|---|
| `stm32-usbd` + `usb-device` + `usbd-serial`（Rust、no_std，等价于 HAL_PCD） | 三个 crate，编程模型与固件其余部分一致 | 低 —— Rust 嵌入式生态里 STM32 USB 就用这套 |
| 厂商 ST C HAL（`USB_DevInit` + PCD） | 要 C 互操作，构建系统要改 | USB 本身风险低，但会把 C 拖进一个 Rust 固件 |

不管走哪条，手写的 `usb.rs` EP0 代码都应当**替换而不是修补**。
它留在 `EP0_EXPERIMENT` 后面，只作为"试过什么"的记录。


### 换成成熟驱动栈，以及现在的进度

三轮寄存器级排查找出三个真实缺陷、却一个症状都没解决，于是手写的 OTG 内核换成
`synopsys-usb-otg` + `usb-device` + `usbd-serial` —— Rust 生态里 Synopsys OTG 核的标准组合。
常量依据都核过：

| 常量 | 来源 |
|---|---|
| 端点数 **9** | RM0468："Device bidirectional endpoints (including EP0) 9" |
| FIFO **1024 字（4 KB）** | HAL 里 `GRXFSIZ = 0x200` 只占接收一半 |
| 核身份 | 从芯片读到 `GSNPSID = 0x4f54330a`（"OT" + 3.30a） |
| 时钟/模式 | 厂商 `.ioc` 用 `USB_OTG_HS`、`Device_Only_FS`、`HSI48`，与本固件一致 |

**当前状态：`usbup` 卡在 `UsbBus::new` 里面，位置已定位。**

`init()` 顶部加了阶段引脚标记，15 秒采集显示引脚拉高后**再没落下**，
说明执行从未离开第一阶段（库的构造函数，它会调 `enable()` → 时钟/稳压器配置）。
不是 fault、不是 panic：

| 检查 | 结果 |
|---|---|
| `CFSR` / `HFSR` | `0` / `0` —— 没有发生 fault |
| 串口上的 panic 消息 | 没有（处理器现在先闪灯再打印，两者都没出现） |
| `PWR_CR3` | `0x07000042` —— `USB33RDY` 已置，那圈等待**跑完了** |
| `RCC_CR` | `0x0000f025` —— HSI48 就绪，那圈也**跑完了** |

也就是说 `power_and_clock()` 里两个有界循环都结束了，卡点在它们**之后**、库里。
下一步：再用两个标记把 `enable()` 和 `UsbBus::new` 本身分开，并检查 `ral-registers` 的
`Mutex` 是否是自旋锁 —— 自旋锁会无限循环且不置 `CFSR`，与现有证据完全吻合。

### 一次自己造成的误读，记录下来

本文档早前写过"`GRSTCTL.CSRST` 卡在 1，证明核完不成软复位"。**那是错的，错在我自己**：
读寄存器前我用 `DHCSR` 把核 halt 住了，而被冻结的核当然完不成复位。
干净的做法是让 CPU 自由运行、复位芯片、再从主机侧置 `CSRST` —— 50ms 内就清零。

**从被冻结的 CPU 上读寄存器，量到的是冻结状态，不是固件行为。**
更糟的是，CPU 之所以看起来"冻结"，是因为 panic 处理器里用了 `bkpt()`，
于是 panic 和死机无法区分，核还被留在 halt 状态。现在处理器改成先闪灯、再走串口打印、
最后 `wfi` 空转 —— 不用 `bkpt`，panic 就不会再冒充"板子死了"。


### 根因：特性开关选错

卡点不在固件，也不在硬件。`synopsys-usb-otg` 把**整个 PHY 选择逻辑**放在
`#[cfg(feature = "hs")]` 后面：

```rust
#[cfg(feature = "hs")]
match self.peripheral.phy_type() {
    PhyType::InternalFullSpeed => {
        modify_reg!(otg_global, regs.global(), GUSBCFG, PHYSEL: 1); // 选内部 FS PHY
    }
    ...
```

用 `feature = "fs"` 编译，这一段**根本不存在** —— `GUSBCFG.PHYSEL` 从未置 1，核停在 ULPI 接口上，
而这块板没有 ULPI PHY。于是核软复位永远完不成，驱动就死等 `while CSRST == 1 {}`。

`fs` 特性是给**纯 FS 核**（F4 的 `OTG_FS`）用的，它的 FIFO 尺寸寄存器是 `DIEPTXF0`。
而这颗芯片的 `USB1_OTG_HS` 是 **HS 核跑 FS 模式**，必须用 `hs` 特性（FIFO 用 `GNPTXFSIZ`）。
换成 `hs` + `HIGH_SPEED = false` + `PhyType::InternalFullSpeed` 之后，`PHYSEL` 正确置位，
后面全部迎刃而解。

### 怎么定位到的

PG7 上打阶段标记，每个 2ms 长（第一次用的背靠背翻转太短，1MS/s 采不到 —— **标记必须长过仪器分辨率**）：

| 标记 | 含义 | 观察 |
|---|---|---|
| A | 进入 `init()` | 有脉冲 |
| B | `UsbBus::new` 返回 | 有脉冲 |
| C | `SerialPort::new` 返回 | 有脉冲 |
| D | 描述符构建返回 | **从未出现** |

所以卡在 `build()` → `alloc()` → `bus.enable()` 里。此时读 `GRSTCTL` 得到 `0x80008001`：
**`CSRST = 1`** —— 核软复位没有完成。对照驱动源码，找到唯一对这个位的无界等待，
而它上面正好是那段 `#[cfg(feature = "hs")]` 的 PHY 配置块；
再读 `GUSBCFG` 得 `0x40001410`，**bit6（PHYSEL）为 0**。两条线索合上。

### 端到端验证

```
usbup                          -> ok, CDC started
/stat/usb                      -> enumerated  true
Windows                        -> "USB 串行设备 (COM32)"  err=0
主机写 "hello-from-host"        -> rx_bytes 15
                               -> last_rx_hex 68 65 6c 6c 6f 2d 66 72 6f 6d 2d 68 6f 73 74
```

字节完全一致，所以这是**数据通路**通了，不只是枚举。

### 两条值得留着的教训

**一个特性开关可以抹掉整块初始化。** `fs` 与 `hs` 不只是调参数，它们**增删代码**。
选错特性不会编译报错，只会静默少一步 —— 而它的症状（复位永远完不成）离原因很远。

**阶段标记必须长过仪器。** 第一次定位用的是背靠背的 `set(true)`/`set(false)`，
低电平只有几个时钟周期，1MS/s 根本看不见；于是那唯一一个上升沿被我读成"卡在 B"，
而实际上 B、C 都已经过去了。


### 管理面现在跑在 USB 上

`Console` 增加了 `Usb`，CLI 完整地跑在 CDC 通道上：

```
COM16 (UART):  console usb                    -> ok, console -> usb
COM32 (CDC):   cat /stat/sched                -> cpu_hz 64000000, overruns 0, tick_missed 0
COM32 (CDC):   cat /ctl/sched/admit           -> budget 400, cost 80, accepted 0, refused 0
COM32 (CDC):   console uart                   -> ok, console -> uart
COM16 (UART):  cat /stat/usb                  -> enumerated true, rx_bytes 50
```

`rx_bytes = 50` 正好是在 USB 上敲的三条命令的字节数，说明这是**真实数据在真实通路上跑**，
不是一次性的握手。

### 三个不是白来的设计决定

**控制台在运行时可切换，不是编译期常量。** 原来它是 `const`，现在改成原子量。原因是**时序**：
USB CDC 要等主机枚举完成才能用，而开机横幅需要马上有地方输出。编译期二选一，要么丢横幅
（选 `Usb`），要么永远用不上 USB（选 `Uart`）。所以 UART 始终作为引入通道初始化，
枚举完成后再用 `console usb` 切过去。

**`poll()` 和 CLI 之间加了环形缓冲。** 两者要的是同一批字节：`poll()` 必须把 usbd-serial
的内部缓冲排空，否则主机发来的数据会一直躺在库里；而 CLI 又要把这些字节当按键取走。
在 `poll()` 里读掉丢弃，CLI 就永远收不到；留在库里不取，库就会堆满。
256 字节的环解决了这个矛盾：`poll()` 只灌、CLI 只取，
并用 `rx_dropped` 把"消费者跟不上"这件事显式暴露出来，而不是静默丢失。

**切换应答写到**旧**控制台。** 否则在串口上敲 `console usb` 会毫无反应 ——
应答被打印到你没在看的那个通道去了。这种细节读起来就像"命令卡死了"。

USB 现在也会开机自启（`USB_AUTOSTART`），插上线就能用。


### P2 真正要回答的问题，答了

负载实验在管理面上跑：一次写入 2000 条命令（32,000 字节）灌进 CDC 通道，远超任何内部缓冲。

| 指标 | 值 |
|---|---|
| `rx_bytes` | **32,030** —— 一点没丢 |
| `rx_dropped` | **0** |
| `rx_pending` | 0 —— 积压全部吃完 |
| `overruns`（调度器周期溢出） | **0** |
| `tick_missed` | **0** |
| 主机写入耗时 | 3,784 ms ≈ 8.4 KB/s |

**实时面纹丝不动。** 32KB 不可信流量穿过管理面，`tick_missed` 和调度器 `overruns` 一个都没涨。
这就是 P2 的主张，而且是量出来的。注意吞吐只有 8.4 KB/s —— 瓶颈是 CLI 逐条处理，不是 USB，
12Mbps 远没吃满，所以管理面并不受限于传输。

### 一个未解决的问题：同样负载下 UART 控制台会卡死

同样的 2000 条命令走 UART（115200，无流控），串口控制台就死了：大约一条命令的输出之后全静默。
收集到的证据：

| 检查 | 结果 |
|---|---|
| `CFSR` / `HFSR` | `0` / `0` —— 没有 fault |
| `CYCCNT` | 在涨 —— CPU 在跑 |
| `USART1 CR1` | `0x0000000D` —— UE/RE/TE 都开着 |
| `USART1 ISR` | `0x006010D8` —— **ORE 置、RXNE 清**，TC 与 TXE 置 |
| 复位 | 立即清掉 `ORE`，控制台恢复 |

`ORE` 一直置着而 `RXNE` 一直清着，意味着**没有任何东西在读 UART** —— CLI 根本没被执行到，
自然也没机会去清溢出。所以是 LOAD 任务卡在别处，而高优先级的实时任务照常运行
（所以 `tick_missed` 没涨）。

三个候选原因都试过，**都没解决**：

1. *溢出处理*：`try_read` 原来完全不管 `ORE`，而 `ORE` 会永久压住 `RXNE`。补上了处理，
   并且按正确顺序在清完之后重读 `ISR` —— 仍然卡死。**修得对，但不是病因。**
2. *每轮做无界工作*：`cli::poll` 原来一次性吃完所有可用输入
   （`while let Some(b) = read_byte()`），持续输入时会把 LOAD 任务长期占住。
   已改为每轮最多 `RD_BUDGET = 64` 字节 —— 仍然卡死。**修得对，但不是病因。**
3. *某条命令把固件切出了 CLI 模式*：没有这种命令，排除。

两个修复都保留（它们各自都对），但**都不是病因**，卡死仍未解释。
现有证据指向"LOAD 任务压根没走到 `cli::poll()`"—— 下一步用定位 USB 卡点时那套引脚标记，
在 `load_iteration` 顶部、`cli::poll` 之前、`cli::poll` 内部各打一个，看它停在哪。

这一小节本身也说明了一件事：**一条不可信通道可以在实时面毫无察觉的情况下打掉一条控制路径。**
控制台全程死着，而 RT 任务照旧保持 1ms 节奏 —— 这既是 P2 想要的隔离，
也提醒一句："实时面没事"不等于"系统没事"。


### 定位 UART 卡死：两个假设都被测量推翻了

在 LOAD 路径的三个位置打引脚标记，用**每组的脉冲个数**区分（1 = `load_iteration` 入口，
2 = `cli::poll()` 之前，3 = 返回之后）。一次采集就能看出执行走到了哪一步。

**第一次的标记根本读不出来，而且错还是在我。** 每个 `blink()` 结尾就是 300µs 低电平，
于是**组内空隙与组间空隙完全相同**。对这种波形做分组分析，无论实际情况如何都会得出
"每组一个脉冲"—— 而我正是据此下了错误结论（"只执行了 A，所以 CLI 没被调用"）。
现在标记结尾多留 2ms 低电平，让分组可分辨。
**标记必须制造出它要支持的那个区分，而不只是"看得见"。**

标记可读之后，15 秒内：

```
组大小分布: {1: 1429, 2: 1429, 3: 1429}  —— A、B、C 都在均匀执行，全程如此
```

所以 `cli::poll()` **确实被调用、也确实返回**，洪水前后都一样。
第一个假设"LOAD 任务卡住"——排除。

接着把控制台状态编码进脉冲个数（1 = uart，2 = usb，3 = rtt），重复洪水实验：

```
组大小分布: {1: 3003}  —— 全程都是 uart，从未改变
```

第二个假设"某处把控制台切走了，所以没人读 UART"——也排除。

但同一次采集显示：洪水之后 LOAD 迭代率**减半**，约 347 次/秒掉到 162 次/秒，且不恢复。
这指向"每轮的开销变大"而不是"停住"：`try_read` 的溢出分支现在会等下一个字节，
而 CLI 的 `while let Some(b)` 循环在第一个 `None` 就退出，于是一轮可能花掉几毫秒只消费一个字节。
162 B/s 对 11.5 KB/s 的到达率，积压只会单调增长。

现状：机制已经说得清了（消费速率塌到到达速率之下，溢出因此永远清不干净），但**还没有修好**。
下一步要试的是：让排空循环跨过瞬时的 `None` 继续取，而不是把第一个 `None` 当成"输入结束"——
115200 下一个字节只有 87µs，`None` 之后紧接着重试才是常态，而不是结束。


### 试了五个修复，卡死依然存在

`try_read` 与 `feed` 都针对溢出做了加固，但洪水下的控制台一个都没救回来：

| 尝试 | 改动 | 结果 |
|---|---|---|
| 1 | `try_read` 里清 `ORE`（它会把 `RXNE` 永久压住） | 仍卡 |
| 2 | 排空循环每轮限 64 字节 | 仍卡 |
| 3 | 排空时容忍瞬时 `None`（连续 8 次、每次隔 30µs） | 仍卡 |
| 4 | 在等待循环**内部**反复清 `ORE`，而不是只清一次 | 仍卡 |
| 5 | 行缓冲到 `LINE_MAX` 时整行丢弃以重新同步 | 仍卡 |

五个改动各自都站得住，都保留了。但**没有一个是病因**。

**最关键的一条测量，以及它留下的矛盾：**

- 大约 96 个字符的回显之后归于静默。**96 正好是 `LINE_MAX`** —— 说明 CLI 一直在吃字节，
  吃到行缓冲上限后就不再产生任何输出。
- 此后 `USART1.ISR` 读出来是 `0x006010D8`：**`ORE` 置、`RXNE` 清**。
- `ORE` 持续多秒不消失，意味着**没有任何东西在读 UART** —— 只要调用一次 `try_read`
  就一定会清它（尝试 1 和 4 都会清）。
- 但引脚标记显示 `cli::poll()` 一直在被进入并返回，均匀稳定。

这两件事不可能同时成立。要么 `cli::poll()` 虽然在跑却没走到 `read_byte()`，
要么代码读的 `USART1.ISR` 并不是那个寄存器读到的值。**这就是当前的真实状态** ——
与其再编第六个猜测，不如把它如实写下来。

**下一步（还没做）：** 把标记打在 `read_byte()` 本身 —— 每次调用一个脉冲，
再数每次 `cli::poll` 里出现多少个。这样不用推理就能回答"输入路径到底进没进"。
如果进了而 `ORE` 仍不消失，那嫌疑就转到寄存器地址假设上
（`USART1 = 0x40011000` 是否与代码实际读的不是同一个东西）。
