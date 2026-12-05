//! CLI 的设备表与读写处理。
//!
//! # 设计要点
//!
//! 设备处理器拿到的是一个 `&mut dyn core::fmt::Write`，**直接往控制台写**，
//! 不构造中间字符串。这样：
//!
//! - no_std 下不需要分配器
//! - 输出边生成边发送，不会因为缓冲不够而截断
//! - 同一个处理器既能打到串口也能打到 RTT，取决于传进来的是谁
//!
//! # 为什么读接口是 `fn(&mut dyn Write)` 而不是返回 `&str`
//!
//! 因为 `/stat/*` 这类内容要现算（次数、周期数），没法是静态字符串。
//! 返回值一律是 `Result<(), ()>`：`Err` 表示设备当前没有数据，
//! CLI 会打印 "not ready" 而不是假装成功 —— 这是计划里
//! "非阻塞语义" 的直接体现。

use core::fmt::Write;

use crate::measure;
use crate::sched;
use crate::time;

pub struct Device {
    pub path: &'static str,
    /// 读处理器。`None` 表示只写。
    pub read: Option<fn(&mut dyn Write) -> Result<(), ()>>,
    /// 写处理器，第二个参数是提交的内容。`None` 表示只读。
    pub write: Option<fn(&str, &mut dyn Write) -> Result<(), ()>>,
    /// 一句话说明，`ls` 里会显示。
    pub note: &'static str,
}

/// 设备表。顺序即 `ls` 的输出顺序。
pub static DEVICES: &[Device] = &[
    Device {
        path: "/stat/sched",
        read: Some(read_sched),
        write: None,
        note: "实时面运行快照",
    },
    Device {
        path: "/stat/measure",
        read: Some(read_measure),
        write: None,
        note: "采样缓冲状态",
    },
    Device {
        path: "/stat/crit",
        read: Some(read_crit),
        write: None,
        note: "中断屏蔽预算实测值",
    },
    Device {
        path: "/dev/log",
        read: Some(read_log),
        write: Some(write_log),
        note: "环形日志；满了丢最旧的，永不阻塞",
    },
    Device {
        path: "/dev/led",
        read: None,
        write: Some(write_led),
        note: "直接写 PG7，绕过实时面（对照用）",
    },
    Device {
        path: "/stat/console",
        read: Some(read_console),
        write: None,
        note: "控制台传输层状态：当前通道与 UART 溢出次数",
    },
    Device {
        path: "/stat/usb",
        read: Some(read_usb),
        write: None,
        note: "USB 设备端状态（Stage 1：只上总线，无描述符）",
    },
    Device {
        path: "/ctl/sched/admit",
        read: Some(read_admit),
        write: Some(write_admit),
        note: "准入控制：每周期受理预算（周期），写 `budget <n>` 调整",
    },
    Device {
        path: "/dev/actuator/led/ctl",
        read: Some(read_led_ctl),
        write: Some(write_led_ctl),
        note: "提交请求，由实时面在下一控制周期生效",
    },
];

pub fn find(path: &str) -> Option<&'static Device> {
    DEVICES.iter().find(|d| d.path == path)
}

// ---------------------------------------------------------------------------
// /stat/sched
// ---------------------------------------------------------------------------

fn read_sched(w: &mut dyn Write) -> Result<(), ()> {
    let _ = writeln!(
        w,
        "cpu_hz        {}",
        time::cpu_hz()
    );
    let _ = writeln!(
        w,
        "overruns      {}",
        sched::OVERRUN.load(core::sync::atomic::Ordering::Relaxed)
    );
    let _ = writeln!(
        w,
        "tick_missed   {}",
        sched::TICK_MISSED.load(core::sync::atomic::Ordering::Relaxed)
    );
    let _ = writeln!(w, "samples       {}", measure::len());
    Ok(())
}

// ---------------------------------------------------------------------------
// /stat/measure
// ---------------------------------------------------------------------------

fn read_measure(w: &mut dyn Write) -> Result<(), ()> {
    let _ = writeln!(w, "buffer        {}/{}", measure::len(), measure::CAP);
    let _ = writeln!(w, "stages        {}", measure::STAGES);
    let _ = writeln!(w, "per_stage     {}", measure::PER_STAGE);
    Ok(())
}

// ---------------------------------------------------------------------------
// /stat/crit
// ---------------------------------------------------------------------------

fn read_crit(w: &mut dyn Write) -> Result<(), ()> {
    let _ = writeln!(w, "declared_max  {} cycles", crate::crit::MAX_MASK_CYCLES);
    let _ = writeln!(w, "{:<20} {:>8} {:>10} {:>8}", "site", "budget", "observed", "viol");
    for i in 0..crate::crit::site_count() {
        let _ = writeln!(
            w,
            "{:<20} {:>8} {:>10} {:>8}",
            crate::crit::SITE_NAMES[i],
            crate::crit::SITE_BUDGETS[i],
            crate::crit::SITE_MAX[i].load(core::sync::atomic::Ordering::Relaxed),
            crate::crit::SITE_VIOLATIONS[i].load(core::sync::atomic::Ordering::Relaxed)
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// /dev/log —— 定长行环形缓冲
// ---------------------------------------------------------------------------

const LOG_LINES: usize = 8;
const LOG_LINE_LEN: usize = 48;

static mut LOG: [[u8; LOG_LINE_LEN]; LOG_LINES] = [[0; LOG_LINE_LEN]; LOG_LINES];
static mut LOG_LEN: [u8; LOG_LINES] = [0; LOG_LINES];
static mut LOG_HEAD: usize = 0; // 下一个要写的位置
static mut LOG_COUNT: usize = 0; // 已写入的总条数（用于判断是否回绕）

fn write_log(text: &str, w: &mut dyn Write) -> Result<(), ()> {
    unsafe {
        let slot = LOG_HEAD;
        let n = text.len().min(LOG_LINE_LEN);
        LOG[slot][..n].copy_from_slice(&text.as_bytes()[..n]);
        LOG_LEN[slot] = n as u8;
        LOG_HEAD = (slot + 1) % LOG_LINES;
        LOG_COUNT += 1;
    }
    let _ = writeln!(w, "ok, buffered");
    Ok(())
}

fn read_log(w: &mut dyn Write) -> Result<(), ()> {
    unsafe {
        if LOG_COUNT == 0 {
            // 没数据时返回 Err，让 CLI 打 "not ready" 而不是空输出
            return Err(());
        }
        let total = LOG_COUNT.min(LOG_LINES);
        // 从最旧的一条开始
        let start = if LOG_COUNT < LOG_LINES {
            0
        } else {
            LOG_HEAD
        };
        for k in 0..total {
            let i = (start + k) % LOG_LINES;
            let n = LOG_LEN[i] as usize;
            let s = core::str::from_utf8(&LOG[i][..n]).unwrap_or("<invalid utf8>");
            let _ = writeln!(w, "{:>2}: {}", LOG_COUNT - total + k + 1, s);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// /dev/led —— 板载蓝灯 PG7
// ---------------------------------------------------------------------------

const GPIOG: usize = 0x5802_1800;
const RCC_AHB4ENR: usize = 0x5802_44E0;
const ODR: usize = 0x14;

/// `/stat/console`：当前控制台与 UART 溢出计数。
///
/// 特意把 UART 溢出单独暴露出来：它是"不可信输入把通道压垮"的直接证据，
/// 而调度器的 `overruns` 是周期溢出，两者不是一回事，不能混在一个名字下。
fn read_console(w: &mut dyn Write) -> Result<(), ()> {
    use core::sync::atomic::Ordering::Relaxed;
    let name = match crate::cli::console() {
        crate::cli::Console::Rtt => "rtt",
        crate::cli::Console::Uart => "uart",
        crate::cli::Console::Usb => "usb",
    };
    let _ = writeln!(w, "console       {}", name);
    let _ = writeln!(w, "uart_overruns {}", crate::uart::RX_OVERRUNS.load(Relaxed));
    let _ = writeln!(w, "rd_calls      {}", crate::cli::RD_CALLS.load(Relaxed));
    let _ = writeln!(w, "rd_somes      {}", crate::cli::RD_SOMES.load(Relaxed));
    let _ = writeln!(w, "try_calls     {}", crate::uart::TRY_CALLS.load(Relaxed));
    let _ = writeln!(w, "usb_rx_bytes  {}", crate::usb_cdc::RX_BYTES.load(Relaxed));
    let _ = writeln!(w, "usb_rx_drop   {}", crate::usb_cdc::RX_DROPPED.load(Relaxed));
    Ok(())
}

fn read_usb(w: &mut dyn Write) -> Result<(), ()> {
    crate::usb_cdc::report(w);
    Ok(())
}

/// `/ctl/sched/admit` 读：预算与受理统计。
fn read_admit(w: &mut dyn Write) -> Result<(), ()> {
    use core::sync::atomic::Ordering::Relaxed;
    let _ = writeln!(
        w,
        "budget        {} cycles/period",
        crate::admit::BUDGET.load(Relaxed)
    );
    let _ = writeln!(
        w,
        "cost_per_submit {} cycles",
        crate::admit::SUBMIT_COST_CYCLES
    );
    let _ = writeln!(
        w,
        "spent_now     {} cycles",
        crate::admit::SPENT.load(Relaxed)
    );
    let _ = writeln!(w, "accepted      {}", crate::admit::ACCEPTED.load(Relaxed));
    let _ = writeln!(w, "refused       {}", crate::admit::REFUSED.load(Relaxed));
    Ok(())
}

/// `/ctl/sched/admit` 写：`budget <周期数>`。
///
/// 允许调低到很小，正是为了让"拒绝"这件事可以被观察到 ——
/// 一个永远不拒绝的限流器是没有被验证过的限流器。
fn write_admit(cmd: &str, w: &mut dyn Write) -> Result<(), ()> {
    use core::sync::atomic::Ordering::Relaxed;
    let Some(rest) = cmd.strip_prefix("budget") else {
        let _ = writeln!(w, "err: 用法 budget <cycles>");
        return Ok(());
    };
    let Ok(n) = rest.trim().parse::<u32>() else {
        let _ = writeln!(w, "err: budget 后面要跟一个整数周期数");
        return Ok(());
    };
    crate::admit::BUDGET.store(n, Relaxed);
    let _ = writeln!(w, "ok, budget = {} cycles/period", n);
    Ok(())
}

/// 真正去动引脚。只能由实时任务调用（见 `ctl::apply_pending`）。
pub fn led_apply(arg: u32) {
    unsafe {
        let r = RCC_AHB4ENR as *mut u32;
        r.write_volatile(r.read_volatile() | (1 << 6));
        let odr = (GPIOG + ODR) as *mut u32;
        let cur = odr.read_volatile();
        let bit = 1u32 << 7;
        odr.write_volatile(match arg {
            0 => cur & !bit,
            1 => cur | bit,
            2 => cur ^ bit,
            _ => cur,
        });
    }
}

/// 把文本命令映射成参数。返回 None 表示不认识。
fn parse_led(cmd: &str) -> Option<u32> {
    match cmd {
        "off" => Some(0),
        "on" => Some(1),
        "toggle" => Some(2),
        _ => None,
    }
}

/// `/dev/actuator/led/ctl` 写：**只入队**，立刻返回。
///
/// 引脚不会在这里被改动 —— 它在下一个控制周期由实时任务改。
///
/// 另支持 `burst <n>`：在同一次调用里连发 n 条，用来观察准入控制的拒绝。
/// 单条 `on`/`off` 永远触发不了拒绝 —— 从终端每秒最多几十条，
/// 每条都落在不同控制周期，预算每次都会充值。**必须在一个周期内打满，才看得见拒绝。**
fn write_led_ctl(cmd: &str, w: &mut dyn Write) -> Result<(), ()> {
    if let Some(rest) = cmd.strip_prefix("burst") {
        let Ok(n) = rest.trim().parse::<u32>() else {
            let _ = writeln!(w, "err: 用法 burst <n>");
            return Ok(());
        };
        let mut ok = 0u32;
        for _ in 0..n {
            // 不打印：打印会拉开时间，正是我们想避免的
            if crate::ctl::submit(crate::ctl::KIND_LED, 2).is_some() {
                ok += 1;
            }
        }
        let _ = writeln!(w, "burst {}: 受理 {}，拒绝 {}", n, ok, n - ok);
        return Ok(());
    }

    let Some(arg) = parse_led(cmd) else {
        let _ = writeln!(w, "err: 只接受 on / off / toggle / burst <n>");
        return Ok(());
    };
    match crate::ctl::submit(crate::ctl::KIND_LED, arg) {
        Some(seq) => {
            let _ = writeln!(w, "submitted seq={} (等待实时面确认)", seq);
        }
        None => {
            let _ = writeln!(w, "err: 队列已满，请求被丢弃（不阻塞，这是有意的）");
        }
    }
    Ok(())
}

/// `/dev/actuator/led/ctl` 读：提交/确认状态。
fn read_led_ctl(w: &mut dyn Write) -> Result<(), ()> {
    use core::sync::atomic::Ordering::Relaxed;
    let acked = crate::ctl::ACKED.load(Relaxed);
    let pending = crate::ctl::pending();
    let _ = writeln!(w, "acked_seq     {}", acked);
    let _ = writeln!(w, "pending       {}", pending);
    let _ = writeln!(
        w,
        "dropped       {}",
        crate::ctl::DROPPED.load(Relaxed)
    );
    let _ = writeln!(
        w,
        "last_latency  {} cycles",
        crate::ctl::LAST_LATENCY.load(Relaxed)
    );
    let _ = writeln!(
        w,
        "max_latency   {} cycles",
        crate::ctl::MAX_LATENCY.load(Relaxed)
    );
    Ok(())
}

fn write_led(cmd: &str, w: &mut dyn Write) -> Result<(), ()> {
    unsafe {
        // GPIOG 时钟（AHB4ENR bit 6）
        let r = RCC_AHB4ENR as *mut u32;
        r.write_volatile(r.read_volatile() | (1 << 6));

        let odr = (GPIOG + ODR) as *mut u32;
        let cur = odr.read_volatile();
        let bit = 1u32 << 7;

        let new = match cmd {
            "on" => cur | bit,
            "off" => cur & !bit,
            "toggle" => cur ^ bit,
            _ => {
                let _ = writeln!(w, "err: 只接受 on / off / toggle");
                return Ok(());
            }
        };
        odr.write_volatile(new);
    }
    let _ = writeln!(w, "ok");
    Ok(())
}
