//! 实验 01：抢占式调度器的干扰量化
//!
//! 目标：在写完整内核之前，测出「低优先级负载对高优先级任务的调度延迟影响」，
//! 以及「带宽限制能否把干扰压下去」。
//!
//! 运行方式见 README。改动 `MODE` 即可切换实验点，无需改其它代码。

#![no_std]
#![no_main]
#![allow(static_mut_refs)]

mod cache;
mod clock;
mod cli;
mod dev;
mod pin;
mod ctl;
mod admit;
mod usb;
mod usb_cdc;
mod uart;
mod context;
mod crit;
mod load;
mod measure;
mod sched;
mod time;

use cortex_m_rt::entry;
use rtt_target::{rprintln, rtt_init_print};

/// 当前实验点。改这一行即可，其它代码不用动。
///
/// | 值            | 对应设计文档的实验 |
/// |---------------|--------------------|
/// | `Mode::Idle`  | 实验 1 基线        |
/// | `Mode::Spin`  | 实验 2 满载 CPU    |
/// | `Mode::Web`   | 实验 3 模拟 Web    |
const MODE: load::Mode = load::Mode::Cli;

/// 是否切到 PLL 550MHz。实验 01/02/03 用 `false`（复位默认 HSI 64MHz），
/// 实验 04 用 `true`。
///
/// 做成常量而不是运行时开关，理由同缓存：频率必须在任何计时开始之前就定下来。
/// 开机是否自动启动 USB CDC。
///
/// 起它约需 20ms（库内部有几次延时等待），换来的是插上线就能枚举。
/// 若哪天不想让 USB 参与启动，把它设为 false。
const USB_AUTOSTART: bool = true;

const USE_PLL: bool = false;

/// 诊断阶段。先用 `Lock` 确认 PLL 参数本身没问题，再改 `Full`。
/// 是否在每个控制周期翻转 PG7（外部时序观测）。
pub const PIN_TRACE_RT: bool = false;

/// 是否在时钟切换前后拉高/拉低 PG7（存活指示）。
///
/// 用来回答那个一直分不清的问题：切换之后固件是死了，还是只是卡在别处。
/// 引脚边沿不依赖 RTT、也不依赖调试口，是唯一无歧义的信号。
pub const PIN_TRACE_CLOCK: bool = false;

/// 是否在启动时回放 `.uninit` 里的历史结果。
const REPLAY_STORED: bool = true;

const PLL_STAGE: clock::Stage = clock::Stage::Full;

/// 目标频率。
///
/// 先用 `M200` 把"切换机制本身是否正确"这一层验证掉，再上 `M550`。
/// 直接冲 550 会把板子搞死，而且分不清是代码写错还是 550 特有约束。
const PLL_TARGET: clock::Target = clock::Target::M200;

/// L1 缓存配置。实验 01/02 用 `Off`，实验 03 用 `I` 与 `ID` 做两档对照。
///
/// 用常量而不是运行时开关：缓存必须在任何计时开始之前就确定状态，
/// 中途切换会让同一批样本处于两种条件下，数据无法归因。
///
/// 拆成两档的目的：把"代码取指变快"和"数据访问变快"的贡献分开。
/// 只报一个"I+D 一共省了多少"，说不清是哪一半省下来的。
const CACHE_MODE: CacheMode = CacheMode::Off;

#[derive(Clone, Copy, PartialEq)]
enum CacheMode {
    /// 全关（复位默认）。
    Off,
    /// 只开 I-Cache。
    I,
    /// I-Cache + D-Cache。
    ID,
}

/// 让调试口在 WFI / Sleep 期间保持在线。
///
/// 实测教训：`DBGMCU_CR.DBG_SLEEP`（bit 0）复位默认是 0，
/// 核心一进 WFI 调试时钟就停，SWD 立刻失联 ——
/// probe-rs 报 "Target device responded with a FAULT response"，
/// 之后连 CPUID 都读不到，必须 `probe-rs reset --connect-under-reset` 才能救回来。
///
/// exp01 的 Idle 模式让负载任务长期 WFI，不置这一位就采不到任何数据。
///
/// DBGMCU 基址是 **0x5C001000**（H7 特有，不是 F4/F7 的 0xE0042000——
/// 后者在这块芯片上读出全 0），CR 在 +0x04。
unsafe fn keep_debug_in_sleep() {
    let cr = 0x5C00_1004 as *mut u32;
    cr.write_volatile(cr.read_volatile() | 1);
}

#[entry]
fn main() -> ! {
    // 默认模式是 NoBlockSkip —— 主机来不及搬就静默丢包（实测 8192 条只剩 ~5690 条）。
    // BlockIfFull 会阻塞等待主机，只影响采样结束后的输出阶段，不污染任何测量值。
    // 宏的形参是 `$mode:path`，所以必须写完整路径，不能只写 BlockIfFull。
    rtt_init_print!(rtt_target::ChannelMode::BlockIfFull, 4096);

    rprintln!("=== exp01: 抢占式调度器干扰量化 ===");
    rprintln!("# CPU {} Hz", time::cpu_hz());
    rprintln!("# 周期 1ms，样本上限 {}", measure::CAP);
    rprintln!("# 模式 {:?}", MODE as u8);
    rprintln!("# uninit block at {:#010x}", measure::block_addr());

    // 外部观测点必须在**配时钟之前**初始化。
    // 早先放在 time::init() 之后，结果时钟切换时 PG7 还是复用/输入模式：
    // ODR 写了但引脚不动，5 秒采集里一个边沿都没有 —— 白测一轮。
    pin::init();
    pin::set(false);

    // 上一次运行若因高时钟无法用 RTT，它会把结果锁进 .uninit 并触发系统复位。
    // 现在芯片回到 HSI，调试口可用，把那份数据打出来就完事了。
    // 时钟测试时必须关掉这条路径：
    // 复位后若 .uninit 里残留上一轮结果，固件会去 dump_stored()，
    // 那里的打印在无人读取 RTT 时会永久阻塞，于是根本到不了时钟切换。
    if REPLAY_STORED && measure::has_results() {
        rprintln!("# 发现 .uninit 里存有上次结果，改为输出而不重新测量");
        measure::dump_stored();
    }

    // 必须在任何 WFI 之前完成，否则调试口先失联就再也改不了了
    unsafe {
        keep_debug_in_sleep();
    }

    // 以下这行必须在切换之前输出 —— 切换之后任何打印都可能阻塞。
    rprintln!("# 即将配置时钟");

    // 时钟必须在 time::init 之前定下来：CYCCNT 清零的时刻要与最终频率一致，
    // 否则所有周期数与时间的换算都会偏。
    // 缓存必须在配时钟**之前**开。
    // 这不是风格问题：板厂参考例程的顺序就是 SCB_EnableICache/DCache 先、
    // SystemClock_Config 后。550MHz 下取指带宽吃紧，先开缓存再升频是它的前提。
    if CACHE_MODE != CacheMode::Off {
        cache::enable_icache();
    }
    if CACHE_MODE == CacheMode::ID {
        cache::enable_dcache();
    }
    rprintln!(
        "# cache: icache={} dcache={}",
        cache::icache_enabled(),
        cache::dcache_enabled()
    );
    if USE_PLL {
        match clock::init(PLL_TARGET, PLL_STAGE) {
            // **成功时不能打印**：此时可能已经跑在目标频率上，调试口若已失步，
            // rprintln!（BlockIfFull）就会永久阻塞。成功与否由 results 里的
            // cpu_hz 字段说明，不靠这行日志。
            Ok(_hz) => {}
            Err(e) => rprintln!("# clock: PLL 配置失败（{}），继续跑 {} Hz", e, clock::cpu_hz()),
        }
    } else {
        rprintln!("# clock: HSI (reset default) {} Hz", clock::cpu_hz());
    }

    time::init();

    // 串口控制台初始化。
    // fCK 传 APB2 时钟：当前 HSI 64MHz、D2PPRE2 分频为 /1（见 clock.rs），
    // 所以 APB2 = 64MHz。若将来改了时钟或分频，这里必须同步改 ——
    // 传错不会报错，只会看到乱码。
    // UART 现在是**始终**初始化的：它是引入通道（bootstrap）。
    // USB CDC 只有在主机枚举完成后才能用，而开机横幅必须立刻有地方输出，
    // 所以不能"二选一"，只能"UART 先通、USB 后加"。
    uart::init(time::cpu_hz(), 115_200);

    // USB CDC。默认开机就起 —— 它和 UART 是两个并行的控制台，
    // 用 `console usb` / `console uart` 切换。
    if USB_AUTOSTART {
        usb_cdc::init();
    }


    // SysTick 必须在调度器初始化之后才能开：init 里设置的是中断优先级，
    // 顺序反了会让第一次 tick 落在一个尚未配置好 PendSV 优先级的系统上。
    sched::init();

    load::set_mode(MODE);
    // 真正要测了，先把上一轮可能残留的结果块清掉
    measure::reset();

    let cp = cortex_m::Peripherals::take().unwrap();
    let mut syst = cp.SYST;
    syst.set_clock_source(cortex_m::peripheral::syst::SystClkSource::Core);
    syst.set_reload(time::cycles_per_ms() - 1);
    syst.clear_current();
    syst.enable_interrupt();
    syst.enable_counter();

    sched::start();
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    // 顺序刻意如此：先做**不依赖任何传输**的动作，再尝试打印。
    //
    // 之前这里是 `rprintln!` 然后 `bkpt()` 死循环，结果有两个坑：
    //   1. RTT 在无人读取时会 BlockIfFull 阻塞 —— panic 现场直接丢失
    //   2. `bkpt` 把核 halt 住，CLI 表现为"死机"，而且我后来 halt 核去读寄存器时
    //      读到的是被冻结的中间状态（曾被误判为"CSRST 卡住"）
    // 现在改成：先闪 PG7（肉眼/逻辑分析仪都能看见），再用串口打印，最后 wfi 空转。
    for _ in 0..6 {
        pin::set(true);
        for _ in 0..300_000 {
            cortex_m::asm::nop();
        }
        pin::set(false);
        for _ in 0..300_000 {
            cortex_m::asm::nop();
        }
    }
    if uart::UART_READY.load(core::sync::atomic::Ordering::Relaxed) {
        use core::fmt::Write as _;
        let mut w = uart::Writer;
        let _ = write!(w, "\r\nPANIC: {}\r\n", info);
    }
    loop {
        cortex_m::asm::wfi();
    }
}

/// 故障取证。
///
/// 为什么值得专门写：HardFault 的默认行为是死循环，什么也不说。
/// 而 CFSR/MMFAR/BFAR + 异常帧能直接指认是哪种 fault、哪条指令、哪个地址。
/// 没有这些，只能靠反汇编猜。
///
/// `ExceptionFrame` 由 cortex-m-rt 自动取出：它已经是硬件压栈后的那 8 个字，
/// 不需要自己算 MSP/PSP 偏移。
#[cortex_m_rt::exception]
unsafe fn HardFault(ef: &cortex_m_rt::ExceptionFrame) -> ! {
    let cfsr = (0xE000_ED28 as *const u32).read_volatile();
    let hfsr = (0xE000_ED2C as *const u32).read_volatile();
    let mmfar = (0xE000_ED34 as *const u32).read_volatile();
    let bfar = (0xE000_ED38 as *const u32).read_volatile();

    // --- 先闪灯，再打印 ---
    // 550MHz 下调试口会失联，任何 rprintln! 都会永久阻塞。
    // 把引脚动作放在**最前面**，才能在不依赖 RTT 的前提下回答一个问题：
    // 异常处理器到底有没有被进入（即 550MHz 下代码还能不能从 flash 取到）。
    // 看到脉冲 = 处理器跑了；完全没有 = 核已经停住，或取指已不可能。
    if crate::PIN_TRACE_CLOCK {
        for _ in 0..10 {
            crate::pin::set(true);
            for _ in 0..100_000 {
                cortex_m::asm::nop();
            }
            crate::pin::set(false);
            for _ in 0..100_000 {
                cortex_m::asm::nop();
            }
        }
    }

    rprintln!("=== HARDFAULT ===");
    rprintln!("# pc   {:#010x}", ef.pc());
    rprintln!("# lr   {:#010x}", ef.lr());
    rprintln!("# xpsr {:#010x}", ef.xpsr());
    rprintln!("# r0 {:#010x} r1 {:#010x} r2 {:#010x} r3 {:#010x}",
        ef.r0(), ef.r1(), ef.r2(), ef.r3());
    rprintln!("# r12 {:#010x}", ef.r12());
    rprintln!("# cfsr {:#010x} hfsr {:#010x}", cfsr, hfsr);
    rprintln!("# mmfar {:#010x} bfar {:#010x}", mmfar, bfar);
    rprintln!("# sp_load {:#010x} sp_rt {:#010x}",
        sched::sp_of(0), sched::sp_of(1));

    // 关掉 SysTick，避免后续 tick 继续制造状态变化，污染现场。
    // 然后死等 —— 刻意不用 bkpt：bkpt 会让核心 halt，probe-rs 收到 halt 就退出，
    // RTT 缓冲区里还没被搬走的输出会全部丢失。wfi 空转则让 probe-rs 继续在线收数据。
    unsafe {
        (0xE000_E010 as *mut u32).write_volatile(0);
    }
    loop {
        cortex_m::asm::wfi();
    }
}
