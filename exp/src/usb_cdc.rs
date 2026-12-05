//! USB CDC：用 `synopsys-usb-otg` + `usb-device` + `usbd-serial`。
//!
//! # 为什么换成这套库
//!
//! 之前手写 OTG 初始化，三轮排查（描述符时机、EP0 使能顺序、PHY 时钟恢复）
//! 每轮都修掉一个真实缺陷，每轮都没能让 IN 数据发出去。剩下的缺陷藏在
//! 厂商驱动已经写对的某个序列里 —— 到了这一步，"重写"已经不比"采用"便宜。
//!
//! `synopsys-usb-otg` 正是给 Synopsys OTG 核实现 `usb-device::UsbBus` 的库，
//! STM32 的 OTG_FS/OTG_HS 都是这个核。它自己带 RAL 寄存器定义，
//! 不需要 PAC，只需实现 `UsbPeripheral` 交代"寄存器在哪、FIFO 多大、几个端点"。
//!
//! # 常量来源
//!
//! - **端点数 9**：RM0468 "Device bidirectional endpoints (including EP0) 9"
//! - **FIFO 1024 字（4 KB）**：HAL 里 `GRXFSIZ = 0x200` 只占接收一半，
//!   故总容量不少于 1024 字；H7 的 OTG_HS 为 4 KB
//! - **GSNPSID 实测 `0x4f54330a`**（"OT" + 3.30a），确认核为 Synopsys OTG
//!
//! # 时钟
//!
//! 与已验证的 Stage 1 一致：HSI48 → `USBSEL=0b11`，并打开内部 USB 稳压器
//! （`PWR_CR3.USB33DEN`）。这三步是硬件供电的前提，换库也省不掉。

use core::sync::atomic::{AtomicBool, Ordering};

use synopsys_usb_otg::{PhyType, UsbBus, UsbPeripheral};
use usb_device::bus::UsbBusAllocator;
use usb_device::device::{StringDescriptors, UsbDevice, UsbDeviceBuilder, UsbVidPid};
use usbd_serial::{SerialPort, USB_CLASS_CDC};

const USB_BASE: usize = 0x4004_0000;
const RCC_CR: usize = 0x5802_4400;
const RCC_AHB1ENR: usize = 0x5802_44D8;
const RCC_D2CCIP2R: usize = 0x5802_4454;
const PWR_CR3: usize = 0x5802_480C;

#[inline(always)]
fn rd(a: usize) -> u32 {
    unsafe { (a as *const u32).read_volatile() }
}
#[inline(always)]
fn wr(a: usize, v: u32) {
    unsafe { (a as *mut u32).write_volatile(v) }
}
#[inline(always)]
fn modify(a: usize, mask: u32, v: u32) {
    wr(a, (rd(a) & !mask) | (v & mask));
}

/// 阶段标记：高电平持续约 2ms，然后拉低约 2ms。
///
/// 之前只做 `set(true); ...; set(false); set(true);` 背靠背翻转，
/// 低电平只维持几个时钟周期 —— 1MS/s 的采样完全看不见，
/// 于是"只抓到一个上升沿"被我误读成"卡在第一阶段"。
/// **标记必须长到仪器能看见，否则测的是仪器不是固件。**
fn mark() {
    crate::pin::set(true);
    cortex_m::asm::delay(128_000); // 64MHz 下约 2ms
    crate::pin::set(false);
    cortex_m::asm::delay(128_000);
}

// ---------------------------------------------------------------------------
// 接收环形缓冲
// ---------------------------------------------------------------------------
//
// 为什么需要它：`poll()` 要把 usbd-serial 的内部缓冲排空，而 CLI 又要逐字节取。
// 如果 `poll()` 直接把数据读走丢掉，CLI 就永远收不到；如果让 CLI 自己去 read，
// 那么在 CLI 不看的时候数据会堆在库里堆满。中间加一层缓冲两边都干净：
// `poll()` 只负责灌，CLI 只负责取。
//
// 只有 LOAD 任务会碰这几个 static，所以不加锁。

const RB_LEN: usize = 256;

static mut RB: [u8; RB_LEN] = [0; RB_LEN];
static mut RB_HEAD: usize = 0;
static mut RB_TAIL: usize = 0;

/// 因为缓冲满而丢掉的字节数。非零说明 CLI 跟不上输入速率。
pub static RX_DROPPED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// 缓冲里当前可读字节数。
pub static RX_PENDING: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

fn rb_push(bytes: &[u8]) {
    unsafe {
        for &b in bytes {
            let next = (RB_HEAD + 1) % RB_LEN;
            if next == RB_TAIL {
                RX_DROPPED.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            RB[RB_HEAD] = b;
            RB_HEAD = next;
        }
        let pend = if RB_HEAD >= RB_TAIL {
            RB_HEAD - RB_TAIL
        } else {
            RB_LEN - RB_TAIL + RB_HEAD
        };
        RX_PENDING.store(pend as u32, Ordering::Relaxed);
    }
}

/// 取一个字节（不阻塞）。CLI 走这里。
pub fn read_byte() -> Option<u8> {
    unsafe {
        if RB_HEAD == RB_TAIL {
            return None;
        }
        let b = RB[RB_TAIL];
        RB_TAIL = (RB_TAIL + 1) % RB_LEN;
        let pend = if RB_HEAD >= RB_TAIL {
            RB_HEAD - RB_TAIL
        } else {
            RB_LEN - RB_TAIL + RB_HEAD
        };
        RX_PENDING.store(pend as u32, Ordering::Relaxed);
        Some(b)
    }
}

/// 写出去。返回实际写入字节数；0 表示主机还没把端口打开。
pub fn write_str(mut data: &[u8]) -> usize {
    let mut total = 0;
    while !data.is_empty() {
        let n = write(data);
        if n == 0 {
            break;
        }
        total += n;
        data = &data[n.min(data.len())..];
    }
    total
}

/// 这个板子的 OTG 实例（PA11/PA12 接的就是它）。
pub struct UsbPeriph;

impl UsbPeriph {
    fn power_and_clock() {
        // 内部 USB 稳压器：不打开 PHY 没供电，总线上什么都看不到
        modify(
            PWR_CR3,
            (1 << 24) | (1 << 25),
            (1 << 24) | (1 << 25),
        );
        let mut n = 0u32;
        while rd(PWR_CR3) & (1 << 26) == 0 && n < 10_000_000 {
            n += 1;
        }
        // HSI48
        modify(RCC_CR, 1 << 12, 1 << 12);
        let mut n = 0u32;
        while rd(RCC_CR) & (1 << 13) == 0 && n < 10_000_000 {
            n += 1;
        }
        // USB 时钟源 = HSI48
        modify(RCC_D2CCIP2R, 0b11 << 20, 0b11 << 20);
        // 内核总线时钟
        modify(RCC_AHB1ENR, 1 << 25, 1 << 25);
        let _ = rd(RCC_AHB1ENR);
    }
}

// SAFETY: 寄存器基址是数据手册给定的固定地址；本工程只有一处 USB 实例。
unsafe impl UsbPeripheral for UsbPeriph {
    const REGISTERS: *const () = USB_BASE as *const ();
    /// 用内置全速 PHY，不是 ULPI 高速
    const HIGH_SPEED: bool = false;
    /// 4 KB FIFO RAM = 1024 个 32 位字
    const FIFO_DEPTH_WORDS: usize = 1024;
    /// RM0468：含 EP0 共 9 个双向端点
    const ENDPOINT_COUNT: usize = 9;

    fn enable() {
        Self::power_and_clock();
    }

    fn ahb_frequency_hz(&self) -> u32 {
        crate::time::cpu_hz()
    }

    fn phy_type(&self) -> PhyType {
        PhyType::InternalFullSpeed
    }
}

// USB 栈需要 'static 的分配器；本工程只有 LOAD 任务会碰这几个对象，
// 用 static mut 是既成做法，但所有访问都集中在下面的函数里。
/// 端点内存池：库会从这里切出各 FIFO。1024 字 = 4 KB，与 FIFO_DEPTH_WORDS 一致。
static mut EP_MEMORY: [u32; 1024] = [0; 1024];

static mut BUS: Option<UsbBusAllocator<UsbBus<UsbPeriph>>> = None;
static mut SERIAL: Option<SerialPort<'static, UsbBus<UsbPeriph>>> = None;
static mut DEV: Option<UsbDevice<'static, UsbBus<UsbPeriph>>> = None;

static READY: AtomicBool = AtomicBool::new(false);
pub static RX_BYTES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
pub static TX_BYTES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
pub static ENUMERATED: AtomicBool = AtomicBool::new(false);
/// 最近一次读到的长度与内容（前 16 字节），供 /stat/usb 判读
pub static LAST_RX_LEN: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
pub static LAST_RX: [core::sync::atomic::AtomicU32; 16] =
    [const { core::sync::atomic::AtomicU32::new(0) }; 16];
/// 描述符构建失败（1 = 字符串超长等）
pub static BUILD_ERR: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// 起 USB 并注册为 CDC 设备。
pub fn init() {
    // 阶段标记：每进一段拉高 PG7、离开拉低。
    // 死循环没有现象的，只有这样才能看出卡在哪一段（逻辑分析仪 CH1 抓 PG7）。
    //   阶段 A：入口
    //   阶段 B：UsbBus::new（内部会调 UsbPeripheral::enable → 时钟/稳压器）
    //   阶段 C：SerialPort::new（分配 3 个端点）
    //   阶段 D：描述符构建
    mark(); // A：进入 init()
    unsafe {
        if BUS.is_some() {
            return;
        }
        // 注意：UsbBus::new 内部会调用 UsbPeripheral::enable()，
        // 所以时钟与稳压器由库触发，不需要在这里重复做。
        // 端点内存必须是 'static mut 切片；用 addr_of_mut! 避免对 static mut 取引用
        let mem: &'static mut [u32] = &mut *core::ptr::addr_of_mut!(EP_MEMORY);
        // B: 库构造（含 enable：HSI48/USBSEL/稳压器/内核复位）
        BUS = Some(UsbBus::new(UsbPeriph, mem));
        mark(); // B 完成

        let bus = BUS.as_ref().unwrap();
        // C: 端点分配（失败会让 usb-device 无限找空闲端点）
        SERIAL = Some(SerialPort::new(bus));
        mark(); // C 完成
        let serial = SERIAL.as_mut().unwrap();

        // 不用 expect：panic 后会阻塞在 RTT 打印上，整个固件看起来"卡死"，
        // 而真正的原因（描述符超长）反而被掩盖了。这里失败就记下来、保持可观测。
        let builder = UsbDeviceBuilder::new(bus, UsbVidPid(0x1209, 0x0001))
            .strings(&[StringDescriptors::default()
                .manufacturer("zaygo")
                .product("zaygo dev")
                .serial_number("0001")]);
        match builder {
            Ok(b) => {
                DEV = Some(b.device_class(USB_CLASS_CDC).build());
            }
            Err(_) => {
                BUILD_ERR.store(1, Ordering::Relaxed);
                READY.store(false, Ordering::Relaxed);
                return;
            }
        }
        let _ = serial;
        mark(); // D：描述符构建完成
    }
    READY.store(true, Ordering::Relaxed);
}

/// 由 LOAD 任务轮询。控制面不能拿中断抢实时任务的机会。
pub fn poll() {
    if !READY.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        let (Some(dev), Some(serial)) = (DEV.as_mut(), SERIAL.as_mut()) else {
            return;
        };
        if dev.poll(&mut [serial]) {
            ENUMERATED.store(
                dev.state() == usb_device::device::UsbDeviceState::Configured,
                Ordering::Relaxed,
            );
        }
        // 把 usbd-serial 的内部缓冲排空，灌进环形缓冲。
        //
        // 不排空的话，主机发来的字节会一直躺在库里：rx_bytes 永远是 0，
        // 现象是「看起来没收到」，实际只是没人去取。
        let mut buf = [0u8; 64];
        loop {
            match serial.read(&mut buf) {
                Ok(n) if n > 0 => {
                    RX_BYTES.fetch_add(n as u32, Ordering::Relaxed);
                    LAST_RX_LEN.store(n as u32, Ordering::Relaxed);
                    for i in 0..n.min(16) {
                        LAST_RX[i].store(buf[i] as u32, Ordering::Relaxed);
                    }
                    rb_push(&buf[..n]);
                }
                _ => break,
            }
        }
    }
}

/// 往 CDC 写。返回实际写入字节数（0 表示主机还没打开端口）。
pub fn write(data: &[u8]) -> usize {
    if !READY.load(Ordering::Relaxed) {
        return 0;
    }
    unsafe {
        if let Some(serial) = SERIAL.as_mut() {
            let n = serial.write(data).unwrap_or(0);
            if n > 0 {
                TX_BYTES.fetch_add(n as u32, Ordering::Relaxed);
            }
            return n;
        }
    }
    0
}

/// 从 CDC 读。返回读到的字节数。
pub fn read(buf: &mut [u8]) -> usize {
    if !READY.load(Ordering::Relaxed) {
        return 0;
    }
    unsafe {
        if let Some(serial) = SERIAL.as_mut() {
            let n = serial.read(buf).unwrap_or(0);
            if n > 0 {
                RX_BYTES.fetch_add(n as u32, Ordering::Relaxed);
            }
            return n;
        }
    }
    0
}

pub fn is_enumerated() -> bool {
    ENUMERATED.load(Ordering::Relaxed)
}

/// `/stat/usb` 用。
pub fn report(w: &mut dyn core::fmt::Write) {
    let _ = writeln!(w, "driver        synopsys-usb-otg 0.5 + usbd-serial");
    let _ = writeln!(w, "ready         {}", READY.load(Ordering::Relaxed));
    let _ = writeln!(w, "enumerated    {}", is_enumerated());
    let _ = writeln!(
        w,
        "rx_bytes      {}",
        RX_BYTES.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        w,
        "tx_bytes      {}",
        TX_BYTES.load(Ordering::Relaxed)
    );
    let _ = writeln!(w, "rx_pending    {}", RX_PENDING.load(Ordering::Relaxed));
    let _ = writeln!(w, "rx_dropped    {}", RX_DROPPED.load(Ordering::Relaxed));
    let _ = writeln!(w, "last_rx_len   {}", LAST_RX_LEN.load(Ordering::Relaxed));
    let n = LAST_RX_LEN.load(Ordering::Relaxed).min(16) as usize;
    {
        use core::fmt::Write as _;
        let _ = write!(w, "last_rx_hex   ");
        for i in 0..n {
            let _ = write!(w, "{:02x} ", LAST_RX[i].load(Ordering::Relaxed) as u8);
        }
        let _ = writeln!(w);
    }
    let _ = writeln!(w, "GSNPSID       {:#010x}", rd(USB_BASE + 0x40));
    let _ = writeln!(w, "PCGCCTL       {:#010x}", rd(USB_BASE + 0xE00));
    let _ = writeln!(w, "DCTL          {:#010x}", rd(USB_BASE + 0x804));
    let _ = writeln!(w, "DSTS          {:#010x}", rd(USB_BASE + 0x808));
    let _ = writeln!(w, "GINTSTS       {:#010x}", rd(USB_BASE + 0x14));
}
