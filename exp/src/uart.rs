//! USART1 轮询驱动（PA9 = TX, PA10 = RX）。
//!
//! 板子把 USART1 和 SWD 放在同一个 2×4 排针上（见 `docs/HARDWARE-NOTES.md` 第 0.1 节），
//! 所以接串口线时 SWD 仍然可用。
//!
//! # 为什么是轮询而不是中断/DMA
//!
//! 这个串口跑在**管理面**，它的职责是"可以被随时打断"，而不是"低延迟"。
//! 轮询实现最简单、不会和实时面抢中断优先级，也便于把整条路径放在
//! LOAD 任务里跑 —— 正好验证"慢速控制台不干扰实时任务"这个论点。
//!
//! 需要吞吐时再换 DMA，但那是 P2 的事。

use core::fmt;

const USART1: usize = 0x4001_1000;
const GPIOA: usize = 0x5802_0000;
const RCC_AHB4ENR: usize = 0x5802_44E0;
const RCC_APB2ENR: usize = 0x5802_44F0;

// USART 寄存器偏移
const CR1: usize = 0x00;
const BRR: usize = 0x0C;
const ISR: usize = 0x1C;
const RDR: usize = 0x24;
const TDR: usize = 0x28;

const CR1_UE: u32 = 1 << 0;
const CR1_RE: u32 = 1 << 2;
const CR1_TE: u32 = 1 << 3;
const ISR_RXNE: u32 = 1 << 5;
const ISR_ORE: u32 = 1 << 3;
const ISR_TXE: u32 = 1 << 7;

// GPIO 寄存器偏移
const MODER: usize = 0x00;
const OSPEEDR: usize = 0x08;
const PUPDR: usize = 0x0C;
const AFRH: usize = 0x24;

#[inline(always)]
fn rd(addr: usize) -> u32 {
    unsafe { (addr as *const u32).read_volatile() }
}

#[inline(always)]
fn wr(addr: usize, v: u32) {
    unsafe { (addr as *mut u32).write_volatile(v) }
}

#[inline(always)]
fn modify(addr: usize, mask: u32, v: u32) {
    wr(addr, (rd(addr) & !mask) | (v & mask));
}

/// 初始化 USART1。`fck` 是 APB2 时钟频率。
///
/// 当前固件跑 HSI 64MHz、默认分频全为 /1，所以 APB2 = 64MHz。
/// 若将来改了 PLL 或 APB2 分频，**必须把真实值传进来**，否则波特率是错的
/// 且不会有任何报错 —— 只会看到乱码。
pub fn init(fck: u32, baud: u32) {
    unsafe {
        // 1) 开时钟
        modify(RCC_AHB4ENR, 1 << 0, 1 << 0); // GPIOAEN
        modify(RCC_APB2ENR, 1 << 4, 1 << 4); // USART1EN
        let _ = rd(RCC_APB2ENR); // 读一次，确保写生效（外设时钟门控的常见要求）

        // 2) PA9/PA10 -> 复用功能 7 (USART1)
        //    MODER 每引脚 2 位：10 = 复用
        modify(GPIOA + MODER, (0b11 << 18) | (0b11 << 20), (0b10 << 18) | (0b10 << 20));
        modify(GPIOA + OSPEEDR, (0b11 << 18) | (0b11 << 20), (0b11 << 18) | (0b11 << 20));
        modify(GPIOA + PUPDR, (0b11 << 18) | (0b11 << 20), (0b01 << 18)); // RX 上拉
        // AFRH 每引脚 4 位：PA9 -> [7:4]，PA10 -> [11:8]
        modify(GPIOA + AFRH, (0xF << 4) | (0xF << 8), (0x7 << 4) | (0x7 << 8));

        // 3) 波特率。OVER8=0 时 USARTDIV = fck / (16 * baud)，
        //    BRR 里整数部分在 [15:4]、小数部分（1/16 为单位）在 [3:0]。
        //    用 u64 做定点运算，避免 u32 相乘溢出（64e6 * 100 已经超 u32）。
        let scaled = (fck as u64 * 100) / (16u64 * baud as u64);
        let mant = (scaled / 100) as u32;
        let frac = ((scaled % 100) * 16 / 100) as u32;
        wr(USART1 + BRR, (mant << 4) | (frac & 0xF));

        // 4) 使能收发
        wr(USART1 + CR1, CR1_UE | CR1_TE | CR1_RE);
    }
    UART_READY.store(true, core::sync::atomic::Ordering::Relaxed);
    unsafe {
    }
}

/// 是否已初始化。panic 处理器要据此决定敢不敢往串口写 ——
/// 未初始化时 `write_byte` 会一直等 TXE，等于把 panic 变成死循环。
pub static UART_READY: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// 不阻塞地取一个字节。
/// UART 接收溢出次数。非零说明输入到达速度超过了 CLI 的消费速度。
pub static RX_OVERRUNS: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

pub fn try_read() -> Option<u8> {
    let isr = rd(USART1 + ISR);

    // 必须先处理 ORE。
    //
    // STM32 的 USART 一旦溢出（ORE），**新数据不再置 RXNE**，直到溢出被清掉。
    // 只看 RXNE 的读法于是会把输入通道永久堵死：
    // 现象是"控制台回到第一条命令的输出之后就再无任何反应"，而 CPU 仍在跑、
    // 也没有 fault、TXE 也正常 —— 完全指不到这里。
    //
    // 清 ORE 的办法是读一次 RDR（读 ISR 已在上面做过）。
    // 被覆盖的那个字节本来就丢了，所以直接丢弃并计数。
    // 注意这里**必须重试一次**，不能清完就 `return None`。
    //
    // 在持续溢出时（主机连发命令），每一轮进来都先撞上 ORE。若清完就返回"没有数据"，
    // 那么 CLI 永远拿不到任何字节 —— 通道看起来就是死的，而 ORE 却确实被清了。
    // 实测正是如此：改了 ORE 处理之后，控制台只在第一条命令后就没反应，
    // `ISR` 里 ORE 反复被清、RXNE 却始终读不到。
    //
    // 正确顺序：清 ORE（读 ISR 已在上面做过，再读 RDR）→ 重新读 ISR → 若 RXNE 已置则取字节。
    if isr & ISR_ORE != 0 {
        // 清溢出：读 ISR（上面已读）再读 RDR。
        let _ = rd(USART1 + RDR);
        RX_OVERRUNS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);

        // **清完之后必须等一小会儿再判断有没有新字节。**
        //
        // 这里是整条饿死链的最后一环，也是最不直观的一环：
        // ORE 置位时 RXNE 是清的（那个字节已经丢了），所以"清完立刻查 RXNE"
        // 必然读到 0 —— 于是每次调用都返回 None。
        // 而 CLI 的输入循环是 `while let Some(b) = read_byte()`，**遇到第一个 None 就退出**，
        // 结果每轮只清一次溢出、一个字节都不消费。
        // 洪水期间 ORE 始终被新数据重新置起，于是通道永久饿死：
        // 消费约 900 B/s，而数据以 11.5 KB/s 到达。
        //
        // 正确做法：清掉溢出后等下一个字节真的到达（115200 下一个字节约 87 us），
        // 再决定返回。等待有界，仍然是非阻塞语义。
        // **在循环里反复清 ORE**，而不是清一次就死等 RXNE。
        //
        // 这是最后一环，也是最容易想错的一环：清掉 ORE 之后，只要新字节还在到达，
        // ORE 会被**再次**置位，而 ORE 一置位 RXNE 就被压住。
        // 于是"清一次 → 等 RXNE"永远等不到，每次调用都空手返回 None，
        // CLI 就在等输入 —— 表现为通道完全死掉，而字节其实全被丢掉了。
        //
        // 正确做法是把它当成一次"冲刷"：循环里每发现 ORE 就再清一次，
        // 直到真的拿到一个字节为止。丢弃的是已经溢出丢掉的那些，拿到的才是有效数据。
        let mut spins = 0u32;
        loop {
            let isr2 = rd(USART1 + ISR);
            if isr2 & ISR_ORE != 0 {
                let _ = rd(USART1 + RDR);
                RX_OVERRUNS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            } else if isr2 & ISR_RXNE != 0 {
                return Some(rd(USART1 + RDR) as u8);
            }
            spins += 1;
            if spins > 20_000 {
                return None;
            }
        }
    }

    if isr & ISR_RXNE != 0 {
        Some(rd(USART1 + RDR) as u8)
    } else {
        None
    }
}

/// 发一个字节（发送寄存器空就返回，不等移完）。
pub fn write_byte(b: u8) {
    while rd(USART1 + ISR) & ISR_TXE == 0 {}
    wr(USART1 + TDR, b as u32);
}

/// 把 `core::fmt::Write` 接到 USART1 上。
pub struct Writer;

impl fmt::Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            // 统一把 \n 变成 \r\n：串口终端需要回车，否则光标只下移不回到行首
            if b == b'\n' {
                write_byte(b'\r');
            }
            write_byte(b);
        }
        Ok(())
    }
}
