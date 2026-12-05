//! USB 设备（USB1_OTG_HS，内置 FS 串行 PHY）。
//!
//! # 为什么 P2 走 USB 而不是以太网
//!
//! 板子没有以太网 PHY/RJ45（见 `docs/HARDWARE-NOTES.md` §7），而 USB 是零成本的：
//! Type-C 直连 `PA11`/`PA12`，芯片内置 FS PHY，主机侧直接出现一个 COM 口。
//! 12Mbps 比以太网慢，但 P2 要证的是"不可信管理面不干扰实时面"，
//! 不是吞吐量 —— 慢一档反而更容易把背压压出来。
//!
//! # 分阶段
//!
//! 这个模块目前只做到 **Stage 1**：稳压器、时钟、内核、连接。
//! 没有描述符、没有 EP0 控制传输，所以主机会报"无法获取设备描述符" ——
//! 但那已经证明电气与时钟链路是通的，是下一步（描述符 + 枚举）的可观测前提。
//!
//! 之所以分阶段：USB 枚举失败时现象很少（"没反应"），
//! 一次性写完再调等于把五个故障点叠在一起。先把"能上总线"钉死。
//!
//! # 寄存器位来源
//!
//! 全部取自 `stm32h723xx.h`，不是凭记忆：
//! - `RCC_CR_HSI48ON_Pos = 12`、`HSI48RDY = 13`
//! - `RCC_D2CCIP2R_USBSEL_Pos = 20`，`RCC_USBCLKSOURCE_HSI48 = 0b11 << 20`
//! - `USB1_OTG_HS_PERIPH_BASE = 0x40040000`，`RCC_AHB1ENR_USB1OTGHSEN_Pos = 25`
//! - `PWR_CR3_USB33DEN/ USBREGEN / USB33RDY = 24 / 25 / 26`
//! - `USB_OTG_GUSBCFG_FDMOD_Pos = 30`、`PHYSEL = 6`
//! - `USB_OTG_GCCFG_PWRDWN_Pos = 16`、`VBDEN = 21`
//! - `USB_OTG_DCTL_SDIS_Pos = 1`

use core::sync::atomic::{AtomicU32, Ordering};

const RCC_CR: usize = 0x5802_4400;
const RCC_AHB1ENR: usize = 0x5802_44D8;
const RCC_AHB1RSTR: usize = 0x5802_4480;
const RCC_D2CCIP2R: usize = 0x5802_4454;
const PWR_CR3: usize = 0x5802_480C;
const USB: usize = 0x4004_0000;

// OTG 寄存器偏移
const GOTGCTL: usize = 0x000;
const GOTGINT: usize = 0x004;
const GAHBCFG: usize = 0x008;
const GUSBCFG: usize = 0x00C;
const GRSTCTL: usize = 0x010;
const GINTSTS: usize = 0x014;
const GINTMSK: usize = 0x018;
const GCCFG: usize = 0x038;
const DCFG: usize = 0x800;
const DCTL: usize = 0x804;
const DSTS: usize = 0x808;
const DIEPMSK: usize = 0x810;
const DOEPMSK: usize = 0x814;
const DAINT: usize = 0x818;
const DAINTMSK: usize = 0x81C;
const DIEPCTL0: usize = 0x900;
const DIEPINT0: usize = 0x908;
const DIEPTSIZ0: usize = 0x910;
const DOEPCTL0: usize = 0xB00;
const DOEPINT0: usize = 0xB08;
const DOEPTSIZ0: usize = 0xB10;
const GRXSTSR: usize = 0x01C;
const GRXSTSP: usize = 0x020;
const GRXFSIZ: usize = 0x024;
const GNPTXFSIZ: usize = 0x028;
const FIFO0: usize = 0x1000;
const DTXFSTS0: usize = 0x918;

const CR_HSI48ON: u32 = 1 << 12;
const CR_HSI48RDY: u32 = 1 << 13;
const AHB1ENR_USB1OTGHSEN: u32 = 1 << 25;
const AHB1RSTR_USB1OTGHSRST: u32 = 1 << 25;
const USBSEL_HSI48: u32 = 0b11 << 20;
const PWR_CR3_USB33DEN: u32 = 1 << 24;
const PWR_CR3_USBREGEN: u32 = 1 << 25;
const PWR_CR3_USB33RDY: u32 = 1 << 26;

const GUSBCFG_FDMOD: u32 = 1 << 30;
const GUSBCFG_PHYSEL: u32 = 1 << 6;
const GUSBCFG_TRDT: u32 = 0b1001 << 10; // 9 = 至少 5 个 AHB 周期，64MHz 下的稳妥值
const GCCFG_PWRDWN: u32 = 1 << 16;
const GCCFG_VBDEN: u32 = 1 << 21;
const DCTL_SDIS: u32 = 1 << 1;
const GRSTCTL_CSRST: u32 = 1 << 0;
const GRSTCTL_AHBIDLE: u32 = 1 << 31;
const GRSTCTL_RXFFLSH: u32 = 1 << 4;
const GRSTCTL_TXFFLSH: u32 = 1 << 5;
const GRSTCTL_TXFNUM_MASK: u32 = 0x1F << 6;

// 端点控制位（头文件已查证）
const DIEPCTL_USBAEP: u32 = 1 << 15;
const DIEPCTL_EPENA: u32 = 1 << 31;
const DOEPCTL_USBAEP: u32 = 1 << 15;
/// EP0 最大包长（全速允许 8/16/32/64）。
const EP0_MPS: u32 = 64;
const DIEPCTL_CNAK: u32 = 1 << 26;
const DOEPCTL_EPENA: u32 = 1 << 31;
const DOEPCTL_CNAK: u32 = 1 << 26;
const DIEPINT_XFRC: u32 = 1 << 0;
const DOEPINT_XFRC: u32 = 1 << 0;
const DOEPINT_STUP: u32 = 1 << 3;

// `*TSIZ0` 的字段位没有宏，取自 Synopsys OTG 数据手册（非 stm32h723xx.h）：
//   DIEPTSIZ0: XFRSIZ[6:0], PKTCNT[20:19]
//   DOEPTSIZ0: XFRSIZ[6:0], PKTCNT[19], STUPCNT[30:29]
const TSIZ_XFRSIZ_MASK: u32 = 0x7F;
const DIEPTSIZ_PKTCNT1: u32 = 1 << 19;
const DOEPTSIZ_PKTCNT1: u32 = 1 << 19;
const DOEPTSIZ_STUPCNT1: u32 = 1 << 29;
const DOEPTSIZ_STUPCNT3: u32 = 0b11 << 29;

// GINTSTS / GINTMSK（头文件已查证）
const INT_SOF: u32 = 1 << 3;
const INT_RXFLVL: u32 = 1 << 4;
const INT_USBSUSP: u32 = 1 << 11;
const INT_USBRST: u32 = 1 << 12;
const INT_ENUMDNE: u32 = 1 << 13;
const INT_IEPINT: u32 = 1 << 18;
const INT_OEPINT: u32 = 1 << 19;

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
    wr(addr, (rd(addr) & !mask) | (v & mask))
}

/// 阶段进度，供 `/stat/usb` 报告。哪一步停住一目了然。
pub static STAGE: AtomicU32 = AtomicU32::new(0);
pub static DSTS_AFTER: AtomicU32 = AtomicU32::new(0);

const STAGE_POWER: u32 = 1;
const STAGE_HSI48: u32 = 2;
const STAGE_CLOCK: u32 = 3;
const STAGE_CORE: u32 = 4;
const STAGE_CONNECTED: u32 = 5;

fn fail(stage: u32) -> Result<(), &'static str> {
    STAGE.store(stage, Ordering::Relaxed);
    Err(match stage {
        STAGE_POWER => "USB 稳压器未就绪（PWR_CR3.USB33RDY 未置位）",
        STAGE_HSI48 => "HSI48 未起振",
        STAGE_CLOCK => "USB 时钟切换失败",
        STAGE_CORE => "USB 内核软复位未完成",
        _ => "未知阶段",
    })
}

/// 起 USB 设备端，并接到总线上。**没有描述符**，主机将报"无法获取设备描述符"。
pub fn init_device() -> Result<(), &'static str> {
    // 1) 内部 USB 稳压器。不做这一步 PHY 没有供电，总线上什么都看不到 ——
    //    这是最容易漏、且症状最像"代码没跑"的一步。
    modify(PWR_CR3, PWR_CR3_USB33DEN | PWR_CR3_USBREGEN, PWR_CR3_USB33DEN | PWR_CR3_USBREGEN);
    let mut n = 0u32;
    while rd(PWR_CR3) & PWR_CR3_USB33RDY == 0 {
        n += 1;
        if n > 10_000_000 {
            return fail(STAGE_POWER);
        }
    }
    STAGE.store(STAGE_POWER, Ordering::Relaxed);

    // 2) HSI48：USB FS 要精确 48MHz，HSI48 是最省事且与主 PLL 解耦的源
    modify(RCC_CR, CR_HSI48ON, CR_HSI48ON);
    let mut n = 0u32;
    while rd(RCC_CR) & CR_HSI48RDY == 0 {
        n += 1;
        if n > 10_000_000 {
            return fail(STAGE_HSI48);
        }
    }
    STAGE.store(STAGE_HSI48, Ordering::Relaxed);

    // 3) 把 USB 时钟源切到 HSI48，然后才开内核时钟
    modify(RCC_D2CCIP2R, 0b11 << 20, USBSEL_HSI48);
    if rd(RCC_D2CCIP2R) & (0b11 << 20) != USBSEL_HSI48 {
        return fail(STAGE_CLOCK);
    }
    // 先复位再开时钟，避免带着不确定状态进配置
    modify(RCC_AHB1RSTR, AHB1RSTR_USB1OTGHSRST, AHB1RSTR_USB1OTGHSRST);
    modify(RCC_AHB1RSTR, AHB1RSTR_USB1OTGHSRST, 0);
    modify(RCC_AHB1ENR, AHB1ENR_USB1OTGHSEN, AHB1ENR_USB1OTGHSEN);
    let _ = rd(RCC_AHB1ENR);
    STAGE.store(STAGE_CLOCK, Ordering::Relaxed);

    // 4) 内核：强制设备模式 + 选 FS 串行 PHY + 打开内部收发器
    //    FDMOD 必须置位：这块板 USB 只做设备（CC 上有 5.1k 下拉，见原理图）
    modify(USB + GUSBCFG, GUSBCFG_FDMOD | GUSBCFG_PHYSEL | GUSBCFG_TRDT,
           GUSBCFG_FDMOD | GUSBCFG_PHYSEL | GUSBCFG_TRDT);
    // AHB 突发与中断屏蔽留默认；先只保证时钟能过
    wr(USB + GCCFG, rd(USB + GCCFG) | GCCFG_PWRDWN | GCCFG_VBDEN);

    // 5) 软复位内核，等 AHB 空闲
    modify(USB + GRSTCTL, GRSTCTL_CSRST, GRSTCTL_CSRST);
    let mut n = 0u32;
    while rd(USB + GRSTCTL) & GRSTCTL_CSRST != 0 {
        n += 1;
        if n > 10_000_000 {
            return fail(STAGE_CORE);
        }
    }
    let mut n = 0u32;
    while rd(USB + GRSTCTL) & GRSTCTL_AHBIDLE == 0 {
        n += 1;
        if n > 10_000_000 {
            return fail(STAGE_CORE);
        }
    }
    STAGE.store(STAGE_CORE, Ordering::Relaxed);

    // 6) 接上总线：清 SDIS。此后主机会开始发 SETUP 请求设备描述符。
    //    Stage 1 没有描述符，所以主机会报错（实测 err=43「设备描述符请求失败」）——
    //    那正是 Stage 1 的判据：电气与时钟链路是通的。
    modify(USB + DCTL, DCTL_SDIS, 0);
    // DSTS.b3..b1 = 枚举速度；b0 = 挂起
    DSTS_AFTER.store(rd(USB + DSTS), Ordering::Relaxed);
    STAGE.store(STAGE_CONNECTED, Ordering::Relaxed);

    let _ = (GOTGCTL, GOTGINT, GAHBCFG, GINTSTS, GINTMSK, DCFG);
    Ok(())
}

/// `/stat/usb` 用：当前阶段与关键寄存器。
pub fn report(w: &mut dyn core::fmt::Write) {
    let st = STAGE.load(Ordering::Relaxed);
    let name = match st {
        0 => "未初始化",
        STAGE_POWER => "稳压器就绪",
        STAGE_HSI48 => "HSI48 就绪",
        STAGE_CLOCK => "时钟已切",
        STAGE_CORE => "内核已复位",
        STAGE_CONNECTED => "已连接总线（无描述符）",
        _ => "?",
    };
    let _ = writeln!(w, "stage         {} ({})", st, name);
    let _ = writeln!(w, "PWR_CR3       {:#010x}", rd(PWR_CR3));
    let _ = writeln!(w, "RCC_CR        {:#010x}", rd(RCC_CR));
    let _ = writeln!(w, "D2CCIP2R      {:#010x}", rd(RCC_D2CCIP2R));
    let _ = writeln!(w, "GUSBCFG       {:#010x}", rd(USB + GUSBCFG));
    let _ = writeln!(w, "GCCFG         {:#010x}", rd(USB + GCCFG));
    let _ = writeln!(w, "DCTL          {:#010x}", rd(USB + DCTL));
    let _ = writeln!(w, "DSTS          {:#010x}  (init 时快照 {:#010x})",
                     rd(USB + DSTS), DSTS_AFTER.load(Ordering::Relaxed));
    let _ = writeln!(w, "GINTSTS       {:#010x}", rd(USB + GINTSTS));
}
