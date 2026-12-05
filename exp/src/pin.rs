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

/// 打 `n` 个脉冲（每个约 0.3ms 高 + 0.3ms 低）。
///
/// 用**脉冲个数**区分位置，这样一次采集就能看出执行走到哪一步，
/// 而不必为每个位置单独烧一次固件。
/// 脉冲宽度取 0.3ms 而不是几个时钟周期：1~2MS/s 的采样必须能看见
/// （之前用背靠背翻转，低电平只有几个周期，采不到，结论全错）。
pub fn blink(n: usize) {
    for _ in 0..n {
        set(true);
        cortex_m::asm::delay(20_000); // 64MHz 下约 0.3ms
        set(false);
        cortex_m::asm::delay(20_000);
    }
    // **组间分隔**：结尾多留一段明显的低电平。
    //
    // 没有这一步，组内空隙与组间空隙完全相同（每个 blink 都以低电平收尾），
    // 于是"每组几个脉冲"根本无从分辨 —— 实测就是所有空隙均为 0.3ms，
    // 分组算法只能得出"每组 1 个"，据此判断"只执行了 A"是错的。
    // 标记设计必须让**分组本身可辨识**，不能只靠脉冲个数。
    for _ in 0..7 {
        cortex_m::asm::delay(20_000); // 约 2ms 的低电平
    }
}
