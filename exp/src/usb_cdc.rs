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
    crate::pin::set(true);
    unsafe {
        if BUS.is_some() {
            crate::pin::set(false);
            return;
        }
        // 注意：UsbBus::new 内部会调用 UsbPeripheral::enable()，
        // 所以时钟与稳压器由库触发，不需要在这里重复做。
        // 端点内存必须是 'static mut 切片；用 addr_of_mut! 避免对 static mut 取引用
        let mem: &'static mut [u32] = &mut *core::ptr::addr_of_mut!(EP_MEMORY);
        // B: 库构造（含 enable：HSI48/USBSEL/稳压器/内核复位）
        BUS = Some(UsbBus::new(UsbPeriph, mem));
        crate::pin::set(false);
        crate::pin::set(true);

        let bus = BUS.as_ref().unwrap();
        // C: 端点分配（失败会让 usb-device 无限找空闲端点）
        SERIAL = Some(SerialPort::new(bus));
        crate::pin::set(false);
        crate::pin::set(true);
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
        crate::pin::set(false);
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
            if dev.state() == usb_device::device::UsbDeviceState::Configured {
                ENUMERATED.store(true, Ordering::Relaxed);
            } else {
                ENUMERATED.store(false, Ordering::Relaxed);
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
    let _ = writeln!(w, "GSNPSID       {:#010x}", rd(USB_BASE + 0x40));
    let _ = writeln!(w, "PCGCCTL       {:#010x}", rd(USB_BASE + 0xE00));
    let _ = writeln!(w, "DCTL          {:#010x}", rd(USB_BASE + 0x804));
    let _ = writeln!(w, "DSTS          {:#010x}", rd(USB_BASE + 0x808));
    let _ = writeln!(w, "GINTSTS       {:#010x}", rd(USB_BASE + 0x14));
}
