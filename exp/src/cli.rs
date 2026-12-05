//! 行编辑与命令分派。
//!
//! 与传输完全解耦：`feed()` 只接受字节、`execute()` 只接受一行文本，
//! 输出统一写进 `&mut dyn core::fmt::Write`。所以同一套逻辑既能跑在
//! USART1 上，也能跑在 RTT 上 —— 后者让没有串口线的环境也能验证行为。
//!
//! # 解析策略
//!
//! 手写解析，不引入依赖。语法只有三条：
//!
//! ```text
//! ls
//! cat <path>
//! echo <text> > <path>
//! ```
//!
//! 刻意**不接受** `>` 出现在文本中间以外的形式，也不做引号转义 ——
//! 声明式、可预测，比"看起来像 shell"更有用。

use core::fmt::Write;

use crate::dev;

pub const LINE_MAX: usize = 96;

pub struct Cli {
    buf: [u8; LINE_MAX],
    len: usize,
    /// 还没打过的提示符是否需要重画（上一次输出不以换行结尾时为真）
    pub dirty: bool,
    /// 因超长被整行丢弃的次数。
    ///
    /// 非零说明有不信任输入把行缓冲填满了 —— 这正是"不可信通道"留下的痕迹，
    /// 值得能观察到，而不是悄悄吞掉。
    pub dropped_lines: u32,
}

impl Cli {
    pub const fn new() -> Self {
        Self {
            buf: [0; LINE_MAX],
            len: 0,
            dirty: false,
            dropped_lines: 0,
        }
    }

    /// 喂一个字节。返回 `Some(行)` 表示收到完整一行。
    pub fn feed(&mut self, b: u8, out: &mut dyn Write) -> Option<&str> {
        match b {
            // 回车与换行都当提交，且忽略随后紧跟的另一个
            b'\r' | b'\n' => {
                if self.len == 0 {
                    return None;
                }
                let n = self.len;
                self.len = 0;
                // SAFETY: buf[..n] 只包含从 &str 拆出的字节（见下方 push）
                return Some(unsafe { core::str::from_utf8_unchecked(&self.buf[..n]) });
            }
            // 退格
            0x08 | 0x7F => {
                if self.len > 0 {
                    self.len -= 1;
                    // 终端里退掉一个字符：退格 + 空格 + 退格
                    let _ = write!(out, "\x08 \x08");
                }
                None
            }
            // 可打印 ASCII
            0x20..=0x7E => {
                if self.len < LINE_MAX {
                    self.buf[self.len] = b;
                    self.len += 1;
                    // 回显，让串口终端有本地回显的效果
                    let _ = write!(out, "{}", b as char);
                } else {
                    // **超长就丢弃整行并重新同步。**
                    //
                    // 不能只是"装满之后静默忽略"：那样行缓冲会永久停在 LINE_MAX，
                    // 而后面每一个字节都不回显、也永远结束不了这一行 ——
                    // 控制台就此彻底静默，连正常的短命令都再也执行不了。
                    //
                    // 实测触发路径：串口被持续灌数据时接收溢出，`\r` 恰好反复被丢弃，
                    // 于是行永远收不到终止符。回显正好停在 96（LINE_MAX）就是证据。
                    //
                    // 丢弃而不是截断执行：截断会拿半条命令去执行，
                    // 在不信任输入的场景下宁可什么都不做。
                    self.len = 0;
                    self.dropped_lines += 1;
                }
                None
            }
            // 其余控制字符忽略
            _ => None,
        }
    }

    /// 重置行缓冲（例如收到 Ctrl-C）。
    pub fn clear_line(&mut self) {
        self.len = 0;
    }
}

/// 执行一行命令，把结果写进 `out`。
pub fn execute(line: &str, out: &mut dyn Write) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }

    let (cmd, rest) = split_first(line);

    match cmd {
        "help" | "?" => help(out),
        "ls" => ls(out),
        "cat" => {
            let path = rest.trim();
            if path.is_empty() {
                let _ = writeln!(out, "err: 用法 cat <path>");
                return;
            }
            match dev::find(path) {
                None => {
                    let _ = writeln!(out, "err: 没有这个设备: {}", path);
                }
                Some(d) => match d.read {
                    None => {
                        let _ = writeln!(out, "err: {} 是只写的", path);
                    }
                    Some(f) => match f(out) {
                        Ok(()) => {}
                        // 非阻塞语义：没数据就说没数据，不假装成功
                        Err(()) => {
                            let _ = writeln!(out, "(not ready)");
                        }
                    },
                },
            }
        }
        "console" => {
            // 切换控制台。注意：应答要**先写到旧控制台**再切，
            // 否则在串口上敲 console usb 会看不到任何回应（回应跑到 USB 去了）。
            let arg = rest.trim();
            let target = match arg {
                "rtt" => Some(Console::Rtt),
                "uart" => Some(Console::Uart),
                "usb" => Some(Console::Usb),
                _ => None,
            };
            match target {
                Some(t) => {
                    let name = match t {
                        Console::Rtt => "rtt",
                        Console::Uart => "uart",
                        Console::Usb => "usb",
                    };
                    let _ = writeln!(out, "ok, console -> {}", name);
                    set_console(t);
                }
                None => {
                    let _ = writeln!(out, "err: 用法 console <rtt|uart|usb>");
                }
            }
        }
        "usbup" => {
            // 手动起 USB。现在走 synopsys-usb-otg + usbd-serial（CDC 类），
            // 描述符与 EP0 状态机由库负责，不再手写。
            crate::usb_cdc::init();
            let _ = writeln!(out, "ok, USB CDC 已启动（等主机枚举）");
        }
        "echo" => {
            // 形式必须是 `echo <text> > <path>`；`>` 只在后半段找
            let rest = rest.trim();
            match rest.split_once('>') {
                None => {
                    let _ = writeln!(out, "err: 用法 echo <text> > <path>");
                }
                Some((text, path)) => {
                    let path = path.trim();
                    let text = text.trim();
                    if path.is_empty() {
                        let _ = writeln!(out, "err: 缺少目标路径");
                        return;
                    }
                    match dev::find(path) {
                        None => {
                            let _ = writeln!(out, "err: 没有这个设备: {}", path);
                        }
                        Some(d) => match d.write {
                            None => {
                                let _ = writeln!(out, "err: {} 是只读的", path);
                            }
                            Some(f) => {
                                let _ = f(text, out);
                            }
                        },
                    }
                }
            }
        }
        _ => {
            let _ = writeln!(out, "err: 未知命令 `{}`，输入 help 看用法", cmd);
        }
    }
}

fn help(out: &mut dyn Write) {
    let _ = writeln!(out, "命令：");
    let _ = writeln!(out, "  ls                     列出所有设备");
    let _ = writeln!(out, "  cat <path>             读一个设备");
    let _ = writeln!(out, "  echo <text> > <path>   向设备提交内容");
    let _ = writeln!(out, "  help                   这段说明");
    let _ = writeln!(out, "  usbup                  启动 USB 设备端（CDC）");
    let _ = writeln!(out, "  console <rtt|uart|usb>  切换控制台");
    let _ = writeln!(out, "");
    let _ = writeln!(out, "所有写入都是「提交请求」，由实时面执行后确认；读取永不阻塞。");
}

fn ls(out: &mut dyn Write) {
    for d in dev::DEVICES {
        let rw = match (d.read.is_some(), d.write.is_some()) {
            (true, true) => "rw",
            (true, false) => "r-",
            (false, true) => "-w",
            (false, false) => "--",
        };
        let _ = writeln!(out, "{}  {:<20} {}", rw, d.path, d.note);
    }
}

fn split_first(s: &str) -> (&str, &str) {
    match s.find(' ') {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, ""),
    }
}

// ---------------------------------------------------------------------------
// 控制台后端与运行器
// ---------------------------------------------------------------------------

/// 输出目标。
///
/// `Rtt` 是**当前能验证的那个** —— 手上没有 USB-TTL，串口线插不上，
/// 所以行为验证走 RTT。`Uart` 是实机形态，代码已写好但未经实测，
/// 这一点在文档里如实标注，不假装验证过。
#[derive(Clone, Copy, PartialEq)]
pub enum Console {
    Rtt,
    Uart,
    Usb,
}

/// 当前控制台。**运行时可切换**，所以用原子量而不是常量。
///
/// 为什么不能是常量：USB CDC 要等主机枚举完才能用，而启动时还没枚举；
/// 若一开始就选 `Usb`，开机横幅会全部丢失。所以默认走 UART，
/// 由 `console usb` 命令在枚举完成后切过去。
static CONSOLE_NOW: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(1); // 1 = Uart

pub fn console() -> Console {
    match CONSOLE_NOW.load(core::sync::atomic::Ordering::Relaxed) {
        0 => Console::Rtt,
        2 => Console::Usb,
        _ => Console::Uart,
    }
}

pub fn set_console(c: Console) {
    let v = match c {
        Console::Rtt => 0u8,
        Console::Uart => 1,
        Console::Usb => 2,
    };
    CONSOLE_NOW.store(v, core::sync::atomic::Ordering::Relaxed);
}

/// 每轮 LOAD 最多消费的输入字节数。
///
/// 太小会让长命令输入变慢，太大则会在持续输入时占住 LOAD 任务。
/// 64 字节 ≈ 一条典型命令，也够一轮里把一行收完。
const RD_BUDGET: u32 = 64;

/// 输入活跃时，连续空读多少次才认为本轮输入已尽。
///
/// 每次空读之间会等半个字符时间，所以 8 次 ≈ 0.7ms，
/// 足够跨过 115200 下 87us 的字节间隔，又不会把一轮拖长。
const RD_MISS_LIMIT: u32 = 8;

/// 是否回放内置脚本。串口模式下关掉，以便真正测试交互输入。
const RUN_SCRIPT: bool = false;

struct RttWriter;
impl Write for RttWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        rtt_target::rprint!("{}", s);
        Ok(())
    }
}

struct UartWriter;
impl Write for UartWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        // 必须复用 uart::Writer —— 它负责把换行展开成 CRLF。
        // 早先这里直接逐字节调 write_byte，少了回车，
        // 表现是空行消失、相邻两行粘在一起（终端只下移不回行首）。
        use core::fmt::Write as _;
        let mut w = crate::uart::Writer;
        w.write_str(s)
    }
}

struct UsbWriter;
impl Write for UsbWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        // 终端需要 CRLF：USB CDC 是裸字节流，不像 UART 有终端驱动帮忙。
        // 不展开的话，输出会逐行右移、不回车。
        let mut buf = [0u8; 128];
        let mut n = 0usize;
        for b in s.bytes() {
            if b == b'\n' {
                if n < buf.len() {
                    buf[n] = b'\r';
                    n += 1;
                }
            }
            if n < buf.len() {
                buf[n] = b;
                n += 1;
            }
            if n == buf.len() {
                crate::usb_cdc::write_str(&buf[..n]);
                n = 0;
            }
        }
        if n > 0 {
            crate::usb_cdc::write_str(&buf[..n]);
        }
        Ok(())
    }
}

/// 按当前配置输出。所有 CLI 输出都必须走这里，不能直接 `rprintln!`，
/// 否则切到 Uart 之后仍会往 RTT 写。
pub fn out<F: FnOnce(&mut dyn Write)>(f: F) {
    match console() {
        Console::Rtt => {
            let mut w = RttWriter;
            f(&mut w);
        }
        Console::Uart => {
            let mut w = UartWriter;
            f(&mut w);
        }
        Console::Usb => {
            let mut w = UsbWriter;
            f(&mut w);
        }
    }
}

/// 从输入源取一个字节。
/// `read_byte` 被调用的次数。
///
/// 用于回答一个只靠波形判定不了的问题：洪水期间输入路径**到底有没有被进入**。
/// 波形只能告诉我"有没有脉冲"，而这里给的是确切的次数 —— 二者对不上时，
/// 说明问题在代码路径上，而不是在硬件状态上。
pub static RD_CALLS: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// `read_byte` 成功取到字节的次数。
pub static RD_SOMES: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

fn read_byte() -> Option<u8> {
    use core::sync::atomic::Ordering::Relaxed;
    RD_CALLS.fetch_add(1, Relaxed);
    let r = match console() {
        // RTT 下行通道没有配置，所以 Rtt 模式下没有交互输入 ——
        // 交互验证改由脚本回放完成（见 [`demo_step`]）。
        Console::Rtt => None,
        Console::Uart => crate::uart::try_read(),
        // USB 的字节由 LOAD 任务在 poll 里灌进环形缓冲，这里只负责取
        Console::Usb => crate::usb_cdc::read_byte(),
    };
    if r.is_some() {
        RD_SOMES.fetch_add(1, Relaxed);
    }
    r
}

static mut RUNNER: Option<Runner> = None;

struct Runner {
    cli: Cli,
    script_idx: usize,
}

/// 回放脚本。每一步执行一条命令，用来在没有串口线的情况下
/// 端到端验证解析、分派、设备读写、错误处理。
const SCRIPT: &[&str] = &[
    "help",
    "ls",
    "cat /stat/sched",
    "cat /stat/measure",
    "cat /stat/crit",
    "cat /dev/log",
    "echo first line > /dev/log",
    "echo second line > /dev/log",
    "cat /dev/log",
    "cat /nope",
    "echo x > /stat/sched",
    "badcmd arg",
    "echo on > /dev/led",
    "echo toggle > /dev/led",
    "echo nonsense > /dev/led",
];

/// 由 LOAD 任务每轮调用一次：先处理串口输入，再（若脚本未放完）回放一步。
///
/// 放在 LOAD 任务里是刻意的 —— 控制台是"不可信负载"，
/// 它慢、它可能阻塞，但它跑在最低优先级上，碰不到实时面。
pub fn poll() {
    unsafe {
        if RUNNER.is_none() {
            RUNNER = Some(Runner {
                cli: Cli::new(),
                script_idx: 0,
            });
            // 首次进入：打招呼并给出提示符。串口终端不会自己显示提示符，
            // 不打印的话用户面对的是空白。
            out(|w| {
                let _ = writeln!(w, "");
                let _ = writeln!(w, "zaygo CLI —— 输入 help 看用法");
                let _ = write!(w, "{}", PROMPT);
            });
        }
        let r = RUNNER.as_mut().unwrap();

        // 1) 串口输入（Uart 模式下才有数据）
        //    no_std 没有分配器，所以把行拷进栈上的定长缓冲再执行，
        //    不能持有 cli.buf 的借用去跨 out() 调用。
        // **每轮最多消费 RD_BUDGET 个字节。**
        //
        // 原来这里是 `while let Some(b) = read_byte()`，即"把当前可用的输入全部吃完"。
        // 在没有持续输入时这没问题；但一旦输入端持续有水（比如主机连续灌命令），
        // 这个循环就**永不退出**，把整个 LOAD 任务占死：
        // 同一轮里后面的工作（USB 轮询、脚本回放）全部得不到执行，
        // 而它自己还在不断地写串口 —— 每个字节都要自旋等 TXE。
        //
        // 这正是"不可信路径里做无界工作"的典型：低频时看不出问题，
        // 一旦输入速率超过消费速率就变成饥饿。给它一个每轮的固定上限，
        // 剩下的字节留在硬件/环形缓冲里，下一轮再取。
        let mut tmp = [0u8; LINE_MAX];
        // **区分"空闲"与"输入活跃"**，这是修掉 UART 饿死的关键。
        //
        // 原来的 `while let Some(b) = read_byte()` 有两个毛病合在一起：
        //   1. 遇到第一个 None 就退出 —— 而 115200 下一个字节要 87us，
        //      一次"没读到"只代表此刻没有，不代表本轮输入结束；
        //   2. 每轮最多只消费到"第一个空为止"的那几个字节。
        // 灌数据时 UART 持续溢出、ORE 反复置位，结果消费速率远低于到达速率，
        // 积压单调增长 —— 通道看起来就是死的。
        //
        // 现在的策略：
        //   - 本轮还没读到任何字节 ⇒ 立刻返回。空闲时不能空转，
        //     否则每次迭代白等几百微秒，LOAD 任务会把 CPU 占满。
        //   - 本轮已经读到过字节 ⇒ 带着容忍继续排空，中间允许短暂空读
        //     （等半个字符的时间再试），把积压一次吃完。
        let mut budget = RD_BUDGET;
        let mut misses = 0u32;
        let mut got_any = false;
        while budget > 0 {
            let b = match read_byte() {
                Some(b) => {
                    got_any = true;
                    misses = 0;
                    b
                }
                None => {
                    if !got_any || misses >= RD_MISS_LIMIT {
                        break;
                    }
                    misses += 1;
                    // 等半个字符的时间（115200 下约 87us 一个字节），再试一次
                    cortex_m::asm::delay(2_000);
                    continue;
                }
            };
            budget -= 1;
            let mut tn = 0usize;
            out(|w| {
                if let Some(s) = r.cli.feed(b, w) {
                    tn = s.len().min(LINE_MAX);
                    tmp[..tn].copy_from_slice(&s.as_bytes()[..tn]);
                }
            });
            if tn > 0 {
                let line = core::str::from_utf8(&tmp[..tn]).unwrap_or("");
                out(|w| {
                    let _ = writeln!(w);
                    execute(line, w);
                    let _ = write!(w, "{}", PROMPT);
                });
            }
        }

        // 2) 脚本回放（每次只走一条，把执行摊到多轮里，避免长时间占住 LOAD 任务）
        if RUN_SCRIPT && r.script_idx < SCRIPT.len() {
            let cmd = SCRIPT[r.script_idx];
            r.script_idx += 1;
            out(|w| {
                let _ = writeln!(w, "{}{}", PROMPT, cmd);
                execute(cmd, w);
            });
        }
    }
}

pub const PROMPT: &str = "zaygo> ";
