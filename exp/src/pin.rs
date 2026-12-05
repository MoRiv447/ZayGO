//! 外部观测点：PG7。
//!
//! # 为什么需要它
//!
//! 目前所有时序结论的数据源都是 **CYCCNT 自测** —— 用固件自己的时钟证明固件自己守时。
//! 这在方法论上是循环的。逻辑分析仪给出的是**外部时间戳**，属于更高一级的证据。
//!
//! # 为什么是翻转而不是窄脉冲
//!
//! 一次翻转只用一个边沿表示一个事件，相邻同极性边沿的间隔 ≈ 2 个周期。
//! 若用几周期的窄脉冲，在 4MS/s 采样下会直接落到采样点之间而看不见；
//! 翻转则对采样率没有要求 —— 只要采样率远高于事件频率，边沿位置就是准确的。
//!
//! # 引脚
//!
//! PG7 是板载蓝灯，同时引到排针上（见 `docs/HARDWARE-NOTES.md` 0.1 节），
//! 所以既能肉眼确认、又能接线观测，不需要牺牲别的外设。

const GPIOG: usize = 0x5802_1800;
const RCC_AHB4ENR: usize = 0x5802_44E0;
const MODER: usize = 0x00;
const ODR: usize = 0x14;

const PIN: u32 = 7;

#[inline(always)]
fn rd(addr: usize) -> u32 {
    unsafe { (addr as *const u32).read_volatile() }
}

#[inline(always)]
fn wr(addr: usize, v: u32) {
    unsafe { (addr as *mut u32).write_volatile(v) }
}

/// 把 PG7 配成推挽输出。可在任意时刻重复调用。
pub fn init() {
    // GPIOG 时钟
    let r = RCC_AHB4ENR as *mut u32;
    unsafe { r.write_volatile(r.read_volatile() | (1 << 6)) };
    // MODER：每引脚 2 位，01 = 通用输出
    let shift = PIN * 2;
    let moder = GPIOG + MODER;
    wr(moder, (rd(moder) & !(0b11 << shift)) | (0b01 << shift));
}

#[inline(always)]
pub fn set(high: bool) {
    let odr = (GPIOG + ODR) as *mut u32;
    unsafe {
        let cur = odr.read_volatile();
        if high {
            odr.write_volatile(cur | (1 << PIN));
        } else {
            odr.write_volatile(cur & !(1 << PIN));
        }
    }
}

#[inline(always)]
pub fn toggle() {
    let odr = (GPIOG + ODR) as *mut u32;
    unsafe { odr.write_volatile(odr.read_volatile() ^ (1 << PIN)) };
}
