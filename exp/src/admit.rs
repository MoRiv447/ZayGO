//! 准入控制：在请求进入实时面**之前**决定收不收。
//!
//! # 为什么"队列满了就丢"还不够
//!
//! [`super::ctl`] 的队列满丢弃是**最后一道**背压：请求已经进了队列结构，
//! 才发现装不下。调用方事先无法知道实时面还能不能承受更多。
//!
//! 准入控制是**第一道**：实时面声明"每个控制周期我最多愿意花多少周期在受理上"，
//! 不可信侧必须在这个预算内提交。超出就当场拒绝，请求根本不会进入队列。
//!
//! 这正是计划里"限流"那一列要的东西 —— 不是让不可信侧自己自觉，
//! 而是给它一个**带价目表**的入口。
//!
//! # 预算怎么定
//!
//! 以周期为单位，单位是 CPU 周期。默认 400 周期 / 控制周期（1ms，64MHz 下 64000 周期），
//! 即 5 条/周期，约 0.6% 的实时预算用于"受理控制请求"。
//!
//! 为什么用周期而不是"条数"：条数会随实现变化，而周期预算直接对应
//! 实时面被占用的时间。条数换成周期只需要一个 `SUBMIT_COST_CYCLES`。
//!
//! # 代价是实测来的，不是拍的
//!
//! `SUBMIT_COST_CYCLES` 取 40，而 `/stat/crit` 里实测 `ctl_submit` 是 34 周期。
//! 取整到 40 是**留了余量**：预算按申报值算，实测值只用来核对申报是否还成立。
//! 若哪天实测涨到 40 以上，说明这段临界区变胖了，`/stat/crit` 会先报出来。

use core::sync::atomic::{AtomicU32, Ordering};

/// 单次受理申报的代价（周期）。
///
/// 曾经是 40（基于 `crit::SITE_CTL_SUBMIT` 实测 34）。
/// 加入准入判断之后实测涨到 66，于是申报值改为 80 留余量 ——
/// **申报低于实测就等于预算在撒谎**，而 `/stat/crit` 正是用来抓这个的。
pub const SUBMIT_COST_CYCLES: u32 = 80;

/// 当前控制周期已用掉的受理预算（周期）。
pub static SPENT: AtomicU32 = AtomicU32::new(0);
/// 每周期预算（周期）。可经 `/ctl/sched/admit` 调整。
pub static BUDGET: AtomicU32 = AtomicU32::new(400);
/// 已受理条数。
pub static ACCEPTED: AtomicU32 = AtomicU32::new(0);
/// 因预算不足被拒条数。
pub static REFUSED: AtomicU32 = AtomicU32::new(0);
/// 因预算被拒而发生过的周期数（用来判断拒绝是否成串）。
pub static REFUSED_PERIODS: AtomicU32 = AtomicU32::new(0);

/// 由实时任务在每个控制周期开头调用，把预算清零。
///
/// **必须由实时面调用**，不能由使用者调用 —— 否则不可信侧可以自己充值预算，
/// 准入控制就形同虚设。这是本模块唯一的权威边界。
pub fn begin_period() {
    let was = SPENT.swap(0, Ordering::Relaxed);
    if was > BUDGET.load(Ordering::Relaxed) {
        // 上个周期透支（理论上不该发生，受理时会挡住），记一笔便于发现实现错误
        REFUSED_PERIODS.fetch_add(1, Ordering::Relaxed);
    }
}

/// 申请一次受理许可。返回 true 表示预算够、可以入队。
///
/// 不阻塞：预算不够就是不够，当场返回 false。
pub fn admit() -> bool {
    let cost = SUBMIT_COST_CYCLES;
    let budget = BUDGET.load(Ordering::Relaxed);
    // 先看总额，再做加法，避免无谓的原子操作
    let cur = SPENT.load(Ordering::Relaxed);
    if cur + cost > budget {
        REFUSED.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    if SPENT.compare_exchange(cur, cur + cost, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        // 与实时任务的 begin_period 撞上了：保守地拒一次，让调用方重试
        REFUSED.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    ACCEPTED.fetch_add(1, Ordering::Relaxed);
    true
}
