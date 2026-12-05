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
/// Power and clock control（0xE00）。bit0 STPPCLK 停 PHY 时钟，bit1 GATEHCLK 门控 HCLK。
const PCGCCTL: usize = 0xE00;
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
const DIEPCTL_EPDIS: u32 = 1 << 30;
const DIEPCTL_SNAK: u32 = 1 << 27;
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

/// EP0 实验开关。
///
/// 默认 **false**：出厂路径只到 Stage 1（上总线、无描述符），那是已验证的。
/// Stage 2 的 EP0 实现在 `EP0_EXPERIMENT = true` 时才会被用到，但它目前
/// **不能工作** —— `DIEPCTL0.MPSIZ` 锁不进去（详见 `exp/README` 的 Stage 2 一节）。
/// 保留代码是为了下次接着查，不是为了让它跑。
pub const EP0_EXPERIMENT: bool = true;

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

    // 6) 先不连接。按 RM0468 62.15.6，FIFO 与 SETUP 接收要配好再上总线；
    //    连接由 `init_ep0()` 的最后一步完成。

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
    let _ = writeln!(w, "setups        {}", SETUPS.load(Ordering::Relaxed));
    let _ = writeln!(w, "last_req      bmReq={:#04x} bRequest={:#04x}",
                     (LAST_REQ.load(Ordering::Relaxed) >> 16) & 0xFF,
                     LAST_REQ.load(Ordering::Relaxed) & 0xFF);
    let _ = writeln!(w, "mps_ready     {}", MPS_READY.load(Ordering::Relaxed));
    let _ = writeln!(w, "DIEPCTL0      {:#010x} (MPSIZ={})", rd(USB + DIEPCTL0),
                     rd(USB + DIEPCTL0) & 0x7FF);
    let _ = writeln!(w, "DCFG          {:#010x} (DAD={})", rd(USB + DCFG),
                     (rd(USB + DCFG) >> 4) & 0x7F);
}

// ---------------------------------------------------------------------------
// Stage 2：描述符与 EP0 控制传输（按 RM0468 62.15.6 的顺序重写）
// ---------------------------------------------------------------------------
//
// 上一版失败的原因，手册写得很清楚（62.14.56 / 62.15.6）：
//
//   1. **MPSIZ 必须在 ENUMDNE 之后才写**：
//      "On the Enumeration Done interrupt (ENUMDNE) ... Program the MPSIZ field
//       in OTG_DIEPCTL0 to set the maximum packet size."
//      在枚举完成前写，核不接收。
//
//   2. **一旦 EPENA 置上，该寄存器变为只读**：
//      "Once endpoint 0 is enabled (EPENA ...), the core modifies this register.
//       The application can only read this register once the core has cleared EPENA."
//      所以先臂端点再写 MPSIZ 是死路：写了也白写，读回永远是 0。
//
// 上一版正是"初始化时就设 MPSIZ + 同时置 EPENA"，两条都踩中，
// 于是呈现为：SETUP 收得到、DIEPTSIZ 臂得对、MPSIZ 恒为 0、数据发不出去。

const DESC_DEVICE: [u8; 18] = [
    18, 0x01, 0x00, 0x02,
    0xFF, 0x00, 0x00, 64,
    0x09, 0x12, // idVendor = 0x1209（pid.codes 公共池，供开源硬件）
    0x01, 0x00, // idProduct = 0x0001
    0x00, 0x01,
    1, 2, 0, 1,
];

const DESC_CONFIG: [u8; 18] = [
    9, 0x02, 18, 0x00, 1, 1, 0, 0x80, 50,
    9, 0x04, 0, 0, 0, 0xFF, 0x00, 0x00, 0,
];

const STR_LANG: [u8; 4] = [4, 0x03, 0x09, 0x04];
const STR_MFR: [u8; 12] = [12, 0x03, b'z', 0, b'a', 0, b'y', 0, b'g', 0, b'o', 0];
const STR_PROD: [u8; 16] = [
    16, 0x03, b'z', 0, b'a', 0, b'y', 0, b'g', 0, b'o', 0, b' ', 0, b'd', 0,
];

#[derive(Clone, Copy, PartialEq)]
enum Ep0State {
    WaitSetup,
    WaitInDone,
    WaitStatusOut,
}

static mut EP0: Ep0State = Ep0State::WaitSetup;
static PENDING_ADDR: AtomicU32 = AtomicU32::new(0xFFFF);
static MPS_READY: AtomicU32 = AtomicU32::new(0); // 0 = 还没在 ENUMDNE 之后设过
pub static SETUPS: AtomicU32 = AtomicU32::new(0);
pub static LAST_REQ: AtomicU32 = AtomicU32::new(0);
pub static LAST_LEN: AtomicU32 = AtomicU32::new(0);

fn spin(limit: u32, mut f: impl FnMut() -> bool) -> bool {
    for _ in 0..limit {
        if f() {
            return true;
        }
    }
    false
}

fn fifo_read(buf: &mut [u8], len: usize) {
    let words = (len + 3) / 4;
    for w in 0..words {
        let v = rd(USB + FIFO0);
        let b = v.to_le_bytes();
        for i in 0..4 {
            let idx = w * 4 + i;
            if idx < len && idx < buf.len() {
                buf[idx] = b[i];
            }
        }
    }
}

fn fifo_write(data: &[u8]) {
    let words = (data.len() + 3) / 4;
    for w in 0..words {
        let mut b = [0u8; 4];
        for i in 0..4 {
            let idx = w * 4 + i;
            if idx < data.len() {
                b[i] = data[idx];
            }
        }
        wr(USB + FIFO0, u32::from_le_bytes(b));
    }
}

/// 把 EP0 IN 端点从"已使能"状态停回可配置状态。
///
/// 手册明确：EPENA 置上后该寄存器对应用只读，必须先让核清掉 EPENA 才能改配置。
fn disable_ep0_in() {
    let c = rd(USB + DIEPCTL0);
    if c & DIEPCTL_EPENA != 0 {
        wr(USB + DIEPCTL0, c | DIEPCTL_EPENA | DIEPCTL_EPDIS | DIEPCTL_SNAK);
        let _ = spin(100_000, || rd(USB + DIEPCTL0) & DIEPCTL_EPENA == 0);
    }
}

/// 臂 EP0 OUT 收 SETUP（STUPCNT=3）。手册"Endpoint initialization on USB reset"第 4 步。
fn arm_setup() {
    wr(USB + DOEPTSIZ0, DOEPTSIZ_STUPCNT3 | DOEPTSIZ_PKTCNT1 | (EP0_MPS & TSIZ_XFRSIZ_MASK));
    wr(USB + DOEPCTL0, DOEPCTL_USBAEP | EP0_MPS | DOEPCTL_EPENA | DOEPCTL_CNAK);
    unsafe { EP0 = Ep0State::WaitSetup };
}

fn send_in(data: &[u8]) {
    fifo_write(data);
    wr(USB + DIEPTSIZ0, (data.len() as u32 & TSIZ_XFRSIZ_MASK) | DIEPTSIZ_PKTCNT1);
    wr(USB + DIEPCTL0, DIEPCTL_USBAEP | EP0_MPS | DIEPCTL_EPENA | DIEPCTL_CNAK);
    unsafe { EP0 = Ep0State::WaitInDone };
}

fn arm_status_out() {
    wr(USB + DOEPTSIZ0, DOEPTSIZ_STUPCNT1 | DOEPTSIZ_PKTCNT1);
    wr(USB + DOEPCTL0, DOEPCTL_USBAEP | EP0_MPS | DOEPCTL_EPENA | DOEPCTL_CNAK);
    unsafe { EP0 = Ep0State::WaitStatusOut };
}

fn stall_ep0() {
    let c = rd(USB + DIEPCTL0);
    wr(USB + DIEPCTL0, c | (1 << 21));
}

fn handle_setup(b: &[u8; 8]) {
    let bm = b[0];
    let req = b[1];
    let wvalue = u16::from_le_bytes([b[2], b[3]]);
    let wlen = u16::from_le_bytes([b[6], b[7]]);
    SETUPS.fetch_add(1, Ordering::Relaxed);
    LAST_REQ.store(((bm as u32) << 16) | req as u32, Ordering::Relaxed);
    LAST_LEN.store(wlen as u32, Ordering::Relaxed);

    // MPSIZ 还没设就不能发 IN 数据 —— 此时只记下请求，不应答。
    if MPS_READY.load(Ordering::Relaxed) == 0 && bm & 0x80 != 0 {
        return;
    }

    if bm & 0x80 != 0 {
        match req {
            0x06 => {
                let ty = (wvalue >> 8) as u8;
                let idx = (wvalue & 0xFF) as u8;
                let src: &[u8] = match ty {
                    0x01 => &DESC_DEVICE,
                    0x02 => &DESC_CONFIG,
                    0x03 => match idx {
                        0 => &STR_LANG,
                        1 => &STR_MFR,
                        _ => &STR_PROD,
                    },
                    _ => &[],
                };
                let n = core::cmp::min(wlen as usize, src.len());
                send_in(&src[..n]);
            }
            0x00 => send_in(&[0, 0]),
            _ => stall_ep0(),
        }
    } else {
        match req {
            0x05 => {
                // 手册"Endpoint initialization on SetAddress": 先写地址，再发状态 IN。
                // 地址要在状态阶段之后才被主机采用，所以挂起到 IN 完成再生效。
                PENDING_ADDR.store((wvalue & 0x7F) as u32, Ordering::Relaxed);
                send_in(&[]);
            }
            0x09 | 0x0B => send_in(&[]),
            _ => stall_ep0(),
        }
    }
}

fn on_bus_reset() {
    modify(USB + DCFG, 0x7F << 4, 0);
    // 复位后 MPSIZ 无效，等下一次 ENUMDNE 再设
    MPS_READY.store(0, Ordering::Relaxed);
    unsafe { EP0 = Ep0State::WaitSetup };
    arm_setup();
}

/// 枚举完成：**在这里**才设 MPSIZ（手册 62.15.6 "Endpoint initialization on enumeration completion"）。
fn on_enum_done() {
    disable_ep0_in();
    wr(USB + DIEPCTL0, DIEPCTL_USBAEP | EP0_MPS);
    wr(USB + DOEPCTL0, DOEPCTL_USBAEP | EP0_MPS);
    MPS_READY.store(1, Ordering::Relaxed);
    arm_setup();
}

fn setup_fifos() {
    // 手册要求：GRXFSIZ ≥ 1 个最大包 + 2 字（状态）+ 10 字（SETUP）= 28 字；取 64 留余量。
    wr(USB + GRXFSIZ, 64);
    // EP0 发送 FIFO ≥ 1 个最大包（16 字）；取 64。
    wr(USB + GNPTXFSIZ, (64 << 16) | 64);
}

fn flush_fifos() {
    modify(USB + GRSTCTL, GRSTCTL_RXFFLSH, GRSTCTL_RXFFLSH);
    let _ = spin(10_000_000, || rd(USB + GRSTCTL) & GRSTCTL_RXFFLSH == 0);
    modify(USB + GRSTCTL, GRSTCTL_TXFFLSH | GRSTCTL_TXFNUM_MASK,
           GRSTCTL_TXFFLSH | (0x10 << 6));
    let _ = spin(10_000_000, || rd(USB + GRSTCTL) & GRSTCTL_TXFFLSH == 0);
}

/// 轮询处理（LOAD 任务调用）。用轮询而不是中断：控制面不能获得高于实时任务的机会。
pub fn poll() -> bool {
    if STAGE.load(Ordering::Relaxed) < STAGE_CONNECTED {
        return false;
    }
    let mut did = false;
    let g = rd(USB + GINTSTS);

    if g & INT_USBRST != 0 {
        on_bus_reset();
        wr(USB + GINTSTS, INT_USBRST);
        did = true;
    }
    if g & INT_ENUMDNE != 0 {
        on_enum_done();
        wr(USB + GINTSTS, INT_ENUMDNE);
        did = true;
    }

    loop {
        if rd(USB + GINTSTS) & INT_RXFLVL == 0 {
            break;
        }
        let st = rd(USB + GRXSTSP);
        let ep = st & 0xF;
        let bcnt = ((st >> 4) & 0x7FF) as usize;
        let pkt = (st >> 17) & 0xF;
        if ep != 0 {
            continue;
        }
        match pkt {
            6 => {
                let mut b = [0u8; 8];
                fifo_read(&mut b, 8);
                handle_setup(&b);
                did = true;
            }
            2 => {
                let mut tmp = [0u8; 64];
                fifo_read(&mut tmp, bcnt.min(64));
            }
            _ => {}
        }
    }

    let ip = rd(USB + DIEPINT0);
    if ip & DIEPINT_XFRC != 0 {
        wr(USB + DIEPINT0, DIEPINT_XFRC);
        let a = PENDING_ADDR.load(Ordering::Relaxed);
        if a != 0xFFFF {
            modify(USB + DCFG, 0x7F << 4, a << 4);
            PENDING_ADDR.store(0xFFFF, Ordering::Relaxed);
            arm_setup();
        } else {
            arm_status_out();
        }
        did = true;
    }

    let op = rd(USB + DOEPINT0);
    if op & DOEPINT_XFRC != 0 {
        wr(USB + DOEPINT0, DOEPINT_XFRC);
        arm_setup();
        did = true;
    }

    did
}

/// Stage 1 之后调用：配 FIFO 与中断屏蔽，臂 SETUP，然后连接。
/// **不在这里设 MPSIZ** —— 那要等 ENUMDNE。
pub fn init_ep0() {
    // ---- 第一步：恢复 PHY 时钟 ----
    // 这是对照厂商 `USB_DevInit` 才发现的漏项，也是之前 EP0 全盘不工作的根因候选：
    //
    //     /* Restart the Phy Clock */
    //     USBx_PCGCCTL = 0U;                     (stm32h7xx_ll_usb.c:330)
    //
    // 软复位之后 STPPCLK/GATEHCLK 可能仍置位：PHY 时钟停着、HCLK 被门控。
    // 此时**全局寄存器仍可读写**（它们在 AHB 域），但**端点寄存器写不进去、读回是旧值**。
    // 这与实测完全吻合：GUSBCFG 能锁、DIEPCTL0.MPSIZ 怎么都锁不住。
    wr(USB + PCGCCTL, 0);

    // ---- 第二步：按 HAL 的顺序清端点 ----
    // 清 TX FIFO 尺寸表
    for i in 0..15 {
        wr(USB + 0x104 + i * 4, 0);
    }
    // EP0：若已使能先 SNAK，否则清零；再清传输尺寸与中断标志
    let c = rd(USB + DIEPCTL0);
    if c & DIEPCTL_EPENA != 0 {
        wr(USB + DIEPCTL0, DIEPCTL_SNAK);
    } else {
        wr(USB + DIEPCTL0, 0);
    }
    wr(USB + DIEPTSIZ0, 0);
    wr(USB + DIEPINT0, 0xFB7F);
    let c = rd(USB + DOEPCTL0);
    if c & DOEPCTL_EPENA != 0 {
        wr(USB + DOEPCTL0, 1 << 27); // DOEPCTL_SNAK
    } else {
        wr(USB + DOEPCTL0, 0);
    }
    wr(USB + DOEPTSIZ0, 0);
    wr(USB + DOEPINT0, 0xFB7F);

    // ---- 第三步：清所有挂起中断 ----
    wr(USB + GINTMSK, 0);
    wr(USB + GINTSTS, 0xBFFF_FFFF);

    setup_fifos();
    flush_fifos();
    // 按 HAL 的集合开：收包 + 总线复位 + 枚举完成 + 挂起 + IN/OUT 端点中断
    wr(USB + GINTMSK, INT_RXFLVL | INT_USBRST | INT_ENUMDNE | INT_USBSUSP
        | INT_IEPINT | INT_OEPINT);
    wr(USB + DIEPMSK, DIEPINT_XFRC);
    wr(USB + DOEPMSK, DOEPINT_XFRC | DOEPINT_STUP);
    wr(USB + DAINTMSK, 0x1 | (0x1 << 16));
    modify(USB + DCFG, 0b11, 0b11);
    // MPSIZ 也在这里设一次：PCGCCTL 恢复后它应该能锁住了。
    // 手册要求在 ENUMDNE 之后设，两处都设互为保险，且便于 /stat/usb 判读。
    wr(USB + DIEPCTL0, DIEPCTL_USBAEP | EP0_MPS);
    wr(USB + DOEPCTL0, DOEPCTL_USBAEP | EP0_MPS);
    modify(USB + GAHBCFG, 1, 1);
    arm_setup();
    modify(USB + DCTL, DCTL_SDIS, 0);
    DSTS_AFTER.store(rd(USB + DSTS), Ordering::Relaxed);
    STAGE.store(STAGE_CONNECTED, Ordering::Relaxed);
}

pub fn enable_device() -> Result<(), &'static str> {
    init_device()?;
    if EP0_EXPERIMENT {
        init_ep0();
    } else {
        // 已验证的 Stage 1：接上总线就结束。主机会报 err=43，属预期。
        modify(USB + DCTL, DCTL_SDIS, 0);
        DSTS_AFTER.store(rd(USB + DSTS), Ordering::Relaxed);
        STAGE.store(STAGE_CONNECTED, Ordering::Relaxed);
    }
    Ok(())
}
