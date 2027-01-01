//! lib.rs — 通达信插件 DLL 入口（TDX PluginTCalcFuncInfo 协议）。
//!
//! 公式调用：`TDXDLL1(Mark, HIGH, LOW, CLOSE)`（Mark 见下表）。
//! 首次调用全量重算管线，同一组输入的后续调用（一条公式最多 20 路）命中缓存：
//! 键是三路原始输入的逐位拷贝（哈希指纹只用于快速排除）。
//!
//! 入口层的三条防线：
//! 1. 输入清洗：NaN/Inf/非正价格的 bar 剔除后再计算（见 `sanitize`）——防「输出错值」；
//! 2. `catch_unwind`：内部 panic 不穿透 FFI，降级为全零输出——防「宿主进程退出」
//!    （Rust panic 穿过 FFI 边界 = 通达信整进程 abort）；
//! 3. release profile 保留 `panic = "unwind"` 与 `overflow-checks`（见 Cargo.toml）：
//!    前者是第 2 条的前提；后者让整数溢出走 panic 被第 2 条接住，
//!    而不是静默回绕后输出「看起来正常」的错位标记。

pub mod chan;

use chan::*;
use std::sync::Mutex;

/// 输出 mark 常量（对外口径见 README「DLL 函数表」，改动须同步公式与 tools/precheck.py）
pub mod mark {
    pub const FX_MARK: usize = 1;
    pub const FX_PRICE: usize = 2;
    pub const BI_MARK: usize = 3;
    pub const BI_PRICE: usize = 4;
    pub const BI_ZS_ZG: usize = 5;
    pub const BI_ZS_ZD: usize = 6;
    pub const BI_ZS_START: usize = 7;
    pub const XD_MARK: usize = 8;
    pub const XD_PRICE: usize = 9;
    pub const XD_ZS_ZG: usize = 10;
    pub const BUY3: usize = 11;
    pub const SELL3: usize = 12;
    pub const BUY2: usize = 13;
    pub const SELL2: usize = 14;
    pub const BUY1: usize = 15;
    pub const SELL1: usize = 16;
    pub const PZ_BEICHI: usize = 17;
    pub const XD_ZS_ZD: usize = 18; // 类二/类三买未实现（输出0），18 复用为线段中枢 ZD
    /// 笔中枢起止（+1 = 中枢首根，-1 = 中枢末根）
    ///
    /// 供主图公式画「上下沿轨线 + 起止竖框」的干净中枢矩形。
    /// 【为何不用 BACKSET】chan2zen/rust-chan 用 `BACKSET(BISE=2, ...)` 反推中枢区间，
    /// 但 BACKSET 是未来函数，历史 bar 会随新数据重绘；这里由 DLL 直接给出无未来函数的标记。
    pub const BI_ZS_EDGE: usize = 19;
    /// 线段中枢起止（+1 = 中枢首根，-1 = 中枢末根）
    pub const XD_ZS_EDGE: usize = 20;
}

/// 全部输出的计算结果
struct Outputs {
    data: Vec<Vec<f32>>, // 下标 = mark-1
}

fn set(out: &mut [Vec<f32>], mark: usize, bar: usize, v: f32) {
    out[mark - 1][bar] = v;
}

/// 长度 `n` 的零行；申请失败走 panic（见 `chan::reserved`），不直接 abort 宿主进程
fn zeroed_row(n: usize) -> Vec<f32> {
    let mut v = chan::reserved(n);
    v.resize(n, 0.0);
    v
}

fn compute_all(bars: &[Bar]) -> Outputs {
    let n = bars.len();
    let mut o = Outputs {
        data: (0..20).map(|_| zeroed_row(n)).collect(),
    };

    // 1) K线合并 + 分型标记
    let ks = merge_and_mark(bars);
    for k in &ks {
        match k.kind {
            Some(Kind::Top) => {
                set(&mut o.data, mark::FX_MARK, k.mark_bar, 1.0);
                set(&mut o.data, mark::FX_PRICE, k.mark_bar, k.feat as f32);
            }
            Some(Kind::Bottom) => {
                set(&mut o.data, mark::FX_MARK, k.mark_bar, -1.0);
                set(&mut o.data, mark::FX_PRICE, k.mark_bar, k.feat as f32);
            }
            _ => {}
        }
    }

    // 2) 笔
    //
    // 【v2 修复】这里必须输出 windows(2) 的**两端点**。
    // `build_strokes` 返回的是完整笔端点序列，相邻两点即构成一笔
    // （tests/parity.rs 用同一 windows(2) 构造笔序列并与 chan.py 逐笔对齐可证），
    // 旧实现只写了武端并 `let _ = a;` 丢弃文端 → 首笔起点缺失、主图第一笔画不出来。
    let eps = build_strokes(bars, &ks);
    for w in eps.windows(2) {
        let (a, b) = (w[0], w[1]);
        for e in [a, b] {
            let bar = ks[e.k].mark_bar;
            set(
                &mut o.data,
                mark::BI_MARK,
                bar,
                if e.top { 1.0 } else { -1.0 },
            );
            set(&mut o.data, mark::BI_PRICE, bar, e.feat as f32);
        }
    }
    let lines = strokes_to_lines(&ks, &eps);

    // 3) 笔中枢
    let pivots = build_pivots(&lines);
    for p in &pivots {
        let s = lines[p.start_li].wen;
        let e = lines[p.end_li].wu;
        for bar in s..=e {
            set(&mut o.data, mark::BI_ZS_ZG, bar, p.zg as f32);
            set(&mut o.data, mark::BI_ZS_ZD, bar, p.zd as f32);
        }
        set(&mut o.data, mark::BI_ZS_START, s, 1.0);
        // 起止标记：s==e 的退化中枢只留 +1，避免 -1 覆盖后公式认不出起点
        set(&mut o.data, mark::BI_ZS_EDGE, s, 1.0);
        if e > s {
            set(&mut o.data, mark::BI_ZS_EDGE, e, -1.0);
        }
    }

    // 4) 线段 + 线段中枢
    let segs = build_segments(&lines);
    for s in &segs {
        set(
            &mut o.data,
            mark::XD_MARK,
            s.wen,
            if s.dir_up { -1.0 } else { 1.0 },
        );
        set(&mut o.data, mark::XD_PRICE, s.wen, s.wen_feat as f32);
        set(
            &mut o.data,
            mark::XD_MARK,
            s.wu,
            if s.dir_up { 1.0 } else { -1.0 },
        );
        set(&mut o.data, mark::XD_PRICE, s.wu, s.wu_feat as f32);
    }
    // 段中枢的线 = 每个线段本身（文→武），全部保留（chan.py 中枢.分析 输入=线段序列）
    let seg_lines: Vec<Line> = segs
        .iter()
        .map(|s| Line {
            wen: s.wen,
            wu: s.wu,
            dir_up: s.dir_up,
            high: s.wen_feat.max(s.wu_feat),
            low: s.wen_feat.min(s.wu_feat),
            wen_feat: s.wen_feat,
            wu_feat: s.wu_feat,
        })
        .collect();
    let xd_pivots = build_pivots(&seg_lines);
    for p in &xd_pivots {
        let s = seg_lines[p.start_li].wen;
        let e = seg_lines[p.end_li].wu;
        for bar in s..=e {
            set(&mut o.data, mark::XD_ZS_ZG, bar, p.zg as f32);
            set(&mut o.data, mark::XD_ZS_ZD, bar, p.zd as f32);
        }
        set(&mut o.data, mark::XD_ZS_EDGE, s, 1.0);
        if e > s {
            set(&mut o.data, mark::XD_ZS_EDGE, e, -1.0);
        }
    }

    // 5) MACD + 买卖点
    let mut closes: Vec<f64> = chan::reserved(bars.len());
    closes.extend(bars.iter().map(|b| b.close));
    let m = macd(&closes, 13, 31, 11);
    let mmds = detect_mmds(&lines, &pivots, &m.hist);
    for mm in &mmds {
        let mk = match mm.kind {
            Mmd::Buy1 => mark::BUY1,
            Mmd::Sell1 => mark::SELL1,
            Mmd::Buy2 => mark::BUY2,
            Mmd::Sell2 => mark::SELL2,
            Mmd::Buy3 => mark::BUY3,
            Mmd::Sell3 => mark::SELL3,
            Mmd::PzBeichi => mark::PZ_BEICHI,
        };
        set(&mut o.data, mk, mm.bar, 1.0);
    }
    o
}

/// 中枢上下沿这类「区间填充」行：被剔除 bar 的位置沿用前一根的值，轨线不因数据空洞断开。
/// 其余行（分型/笔/买卖点等点标记）在空洞处保持 0，不伪造标记。
const RANGE_ROWS: [usize; 4] = [
    mark::BI_ZS_ZG,
    mark::BI_ZS_ZD,
    mark::XD_ZS_ZG,
    mark::XD_ZS_ZD,
];

/// 把 TDX 传入的 HIGH/LOW/CLOSE 三路序列转成有效 K 线。
///
/// 【为何剔除而不是置 0】置 0 的 bar 会以「价格 0 的 K 线」参与合并与分型判定，
/// 被识别成底分型并挤掉真实低点成为笔端点——主图笔画到 0 轴、MACD 被 0 收盘价
/// 污染出假背驰。停牌/缺数/数据源损坏的 bar 应当视作「不存在」。
/// 返回 (有效 K 线, 有效 K 线在原始序列中的下标)；没有剔除时下标为 None。
fn sanitize(a: &[f32], b: &[f32], c: &[f32]) -> (Vec<Bar>, Option<Vec<usize>>) {
    let n = a.len();
    let mut bars = chan::reserved(n); // 容量 = n，之后的 push 不会再分配
    let mut idx: Option<Vec<usize>> = None;
    for i in 0..n {
        let (h, l, cl) = (a[i], b[i], c[i]);
        if !(h.is_finite() && l.is_finite() && cl.is_finite() && h > 0.0 && l > 0.0 && cl > 0.0) {
            // 首次遇到非法 bar：此前全部有效，补记下标
            if idx.is_none() {
                // 容量 = n，之后的 push 不会再分配
                let mut ix = chan::reserved::<usize>(n);
                ix.extend(0..bars.len());
                idx = Some(ix);
            }
            continue;
        }
        // 个别数据源把最高/最低写反：按字段名纠正，而不是当成一根「高<低」的坏 K 线
        let (h, l) = if h < l { (l, h) } else { (h, l) };
        bars.push(Bar {
            ts: bars.len() as i64,
            open: 0.0,
            high: h as f64,
            low: l as f64,
            close: cl as f64,
        });
        if let Some(ix) = idx.as_mut() {
            ix.push(i);
        }
    }
    (bars, idx)
}

/// 由三路原始序列算出 20 路输出，行长度 = 原始序列长度。
fn compute_from_raw(a: &[f32], b: &[f32], c: &[f32]) -> Outputs {
    let (bars, idx) = sanitize(a, b, c);
    let mut outs = compute_all(&bars);
    if let Some(idx) = idx {
        for (m, row) in outs.data.iter_mut().enumerate() {
            let carry = RANGE_ROWS.contains(&(m + 1));
            *row = scatter(row, &idx, a.len(), carry);
        }
    }
    outs
}

/// 把「仅含有效 bar」的一行散射回原始长度；`carry` 决定空洞处沿用前值还是置 0。
fn scatter(row: &[f32], idx: &[usize], n: usize, carry: bool) -> Vec<f32> {
    let mut full = zeroed_row(n);
    let (mut t, mut last) = (0usize, 0.0f32);
    for (i, v) in full.iter_mut().enumerate() {
        if t < idx.len() && idx[t] == i {
            last = row[t];
            t += 1;
            *v = last;
        } else if carry {
            *v = last;
        }
    }
    full
}

/// 缓存槽数上限；缓存总内存预算 [`CACHE_BUDGET`] 放不下时自动减槽（至少 1 槽）。
const MAX_SLOTS: usize = 4;
/// 缓存总内存预算：单槽 ≈ 输入拷贝 12 B/bar + 20 路输出 80 B/bar。
/// 32 位通达信进程地址空间有限，几十万根K线时留 2~4 槽，再大就退回单槽。
const CACHE_BUDGET: usize = 64 << 20;

/// 输入指纹（FNV-1a 64 位）：只用来**快速排除**，不是命中依据。
fn fingerprint(a: &[f32], b: &[f32], c: &[f32]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    for i in 0..a.len() {
        let w = ((a[i].to_bits() as u64) << 32)
            ^ (b[i].to_bits() as u64)
            ^ ((c[i].to_bits() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 17);
        h = (h ^ w).wrapping_mul(FNV_PRIME);
    }
    h
}

/// 两段 f32 逐位相等（-0.0 ≠ +0.0、NaN 按载荷比较：输入位不同就当不同输入，宁可 miss）
fn same_bits(x: &[f32], y: &[f32]) -> bool {
    x.len() == y.len() && x.iter().zip(y).all(|(p, q)| p.to_bits() == q.to_bits())
}

/// 一个缓存条目
struct Entry {
    /// 输入指纹（快速排除用）
    fp: u64,
    /// 三路原始输入的逐位拷贝（a ‖ b ‖ c）
    input: Box<[f32]>,
    outs: Outputs,
    /// 最近一次使用序号（LRU）
    stamp: u64,
}

impl Entry {
    /// 命中判定：输入**逐位相等**。指纹相同只是前提——只认指纹的话，哈希碰撞会把
    /// 另一组数据的旧结果当命中输出（静默错值）；多一趟 O(n) 位比较换确定性正确。
    fn matches(&self, a: &[f32], b: &[f32], c: &[f32], fp: u64) -> bool {
        if self.fp != fp {
            return false;
        }
        let n = a.len();
        self.input.len() == 3 * n
            && same_bits(&self.input[..n], a)
            && same_bits(&self.input[n..2 * n], b)
            && same_bits(&self.input[2 * n..], c)
    }
}

/// 结果缓存：同一组原始输入（HIGH/LOW/CLOSE 三路）的 20 路输出只算一次，一条公式的
/// 后续 19 路调用直接拷贝。键取自**原始**输入（含非法 bar）：同一组输入恒得同一组输出。
///
/// 多槽 LRU：通达信的界面线程与选股线程可能交替喂不同品种，单槽会互相挤掉、每一路都重算。
struct Cache {
    slots: Vec<Option<Entry>>,
    tick: u64,
}

impl Cache {
    const fn new() -> Self {
        Cache {
            slots: Vec::new(),
            tick: 0,
        }
    }

    /// 命中则返回条目（并刷新 LRU）
    fn get(&mut self, a: &[f32], b: &[f32], c: &[f32]) -> Option<&Entry> {
        let fp = fingerprint(a, b, c);
        self.tick += 1;
        let tick = self.tick;
        let i = self
            .slots
            .iter()
            .position(|e| e.as_ref().is_some_and(|e| e.matches(a, b, c, fp)))?;
        let e = self.slots[i].as_mut().unwrap();
        e.stamp = tick;
        Some(e)
    }

    /// 写入一条结果；槽数按内存预算自适应。`n` 大到 3n 会溢出的输入不缓存。
    fn put(&mut self, a: &[f32], b: &[f32], c: &[f32], outs: Outputs) {
        let Some(n3) = a.len().checked_mul(3) else {
            return;
        };
        let fp = fingerprint(a, b, c);
        // 算的这段时间里别的线程可能已写入同一组输入：不重复占槽
        if self
            .slots
            .iter()
            .any(|e| e.as_ref().is_some_and(|e| e.matches(a, b, c, fp)))
        {
            return;
        }
        let per_slot = 92usize.saturating_mul(a.len()).max(1);
        let cap = (CACHE_BUDGET / per_slot).clamp(1, MAX_SLOTS);
        if self.slots.len() < cap {
            self.slots.push(None);
        } else if self.slots.len() > cap {
            // 数据变长、预算放不下这么多槽：只留最近用过的 cap 个
            let stamp = |e: &Option<Entry>| e.as_ref().map_or(0, |e| e.stamp);
            self.slots.sort_by_key(|e| std::cmp::Reverse(stamp(e)));
            self.slots.truncate(cap);
        }
        let pos = self
            .slots
            .iter()
            .position(|e| e.is_none())
            .unwrap_or_else(|| {
                let stamp = |e: &Option<Entry>| e.as_ref().map_or(0, |e| e.stamp);
                let mut pos = 0;
                for i in 1..self.slots.len() {
                    if stamp(&self.slots[i]) < stamp(&self.slots[pos]) {
                        pos = i;
                    }
                }
                pos
            });
        let mut input = Vec::new();
        if input.try_reserve_exact(n3).is_err() {
            return; // 缓存只是加速，存不下就不缓存
        }
        input.extend_from_slice(a);
        input.extend_from_slice(b);
        input.extend_from_slice(c);
        self.tick += 1;
        self.slots[pos] = Some(Entry {
            fp,
            input: input.into_boxed_slice(),
            outs,
            stamp: self.tick,
        });
    }
}

static CACHE: Mutex<Cache> = Mutex::new(Cache::new());

/// 把 `outs` 里 mark 对应的一行拷进 `out`（先清零；mark 越界或行较短的部分保持 0）
fn copy_row(outs: &Outputs, mark: usize, out: &mut [f32]) {
    if let Some(row) = outs.data.get(mark.wrapping_sub(1)) {
        let m = row.len().min(out.len());
        out[..m].copy_from_slice(&row[..m]);
    }
}

/// 把 mark 对应的一行写进 `out`：命中缓存则锁内拷贝（零分配），否则锁外全量重算。
fn fill_row(mark: usize, a: &[f32], b: &[f32], c: &[f32], out: &mut [f32]) {
    out.fill(0.0);
    // 锁中毒（持有锁时 panic）后直接接管内部状态：条目只在完整写入后才可见，无半截状态。
    let hit = {
        let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        match cache.get(a, b, c) {
            Some(e) => {
                copy_row(&e.outs, mark, out);
                true
            }
            None => false,
        }
    };
    if hit {
        return;
    }
    // 未命中：全量重算放在锁外——几十万根K线要上百毫秒，不能让一个品种的重算
    // 挡住其它线程的命中与计算。
    let outs = compute_from_raw(a, b, c);
    copy_row(&outs, mark, out);
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    cache.put(a, b, c, outs);
}

/// TDX 计算函数签名：fn(DataLen, pfOUT, pfINa=HIGH, pfINb=LOW, pfINc=CLOSE)
type CalcFunc = unsafe extern "C" fn(i32, *mut f32, *const f32, *const f32, *const f32);

/// FFI 安全入口：catch_unwind 防止任何 Rust panic 穿透到 TDX 进程
unsafe fn run_calc(
    mark: usize,
    data_len: i32,
    pf_out: *mut f32,
    a: *const f32,
    b: *const f32,
    c: *const f32,
) {
    let n = data_len.max(0) as usize;
    if n == 0 || pf_out.is_null() || a.is_null() || b.is_null() || c.is_null() {
        return;
    }
    let out = std::slice::from_raw_parts_mut(pf_out, n);
    // catch_unwind：任何 panic 都不穿透 FFI，输出全零。
    // 输入切片也在闭包内构造——整条「读输入 → 查缓存 → 重算 → 写出」路径都在保护范围内。
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (sa, sb, sc) = (
            std::slice::from_raw_parts(a, n),
            std::slice::from_raw_parts(b, n),
            std::slice::from_raw_parts(c, n),
        );
        fill_row(mark, sa, sb, sc, out);
    }));
    if result.is_err() {
        // 可能已写了一半 → 整行清零，绝不把半截结果留给 TDX
        out.fill(0.0);
    }
}

macro_rules! calc_func {
    ($name:ident, $mark:expr) => {
        /// TDX 公式计算入口：输出 mark = $mark 对应的结果序列。
        ///
        /// # Safety
        ///
        /// 由通达信进程按 TDX 插件协议调用，调用方必须保证：
        /// - `pf_ina` / `pf_inb` / `pf_inc` 各指向至少 `data_len` 个可读的 `f32`
        ///   （依次为 HIGH / LOW / CLOSE 序列）；
        /// - `pf_out` 指向至少 `data_len` 个可写的 `f32`；
        /// - 三个输入缓冲区在本次调用全程保持有效（本函数不保存指针、不做异步）。
        ///
        /// 任一条件被违反即未定义行为。`data_len <= 0` 或任一指针为空时安全返回；
        /// 输入含 NaN/Inf/非正价格的 bar 被剔除（该位置输出 0，中枢上下沿用前值）；
        /// 内部 panic 被 catch_unwind 捕获、整行输出全零，不会穿透到 TDX 进程。
        #[no_mangle]
        pub unsafe extern "C" fn $name(
            data_len: i32,
            pf_out: *mut f32,
            pf_ina: *const f32,
            pf_inb: *const f32,
            pf_inc: *const f32,
        ) {
            run_calc($mark, data_len, pf_out, pf_ina, pf_inb, pf_inc)
        }
    };
}

calc_func!(calc_fx_mark, 1);
calc_func!(calc_fx_price, 2);
calc_func!(calc_bi_mark, 3);
calc_func!(calc_bi_price, 4);
calc_func!(calc_bi_zs_zg, 5);
calc_func!(calc_bi_zs_zd, 6);
calc_func!(calc_bi_zs_start, 7);
calc_func!(calc_xd_mark, 8);
calc_func!(calc_xd_price, 9);
calc_func!(calc_xd_zs_zg, 10);
calc_func!(calc_buy3, 11);
calc_func!(calc_sell3, 12);
calc_func!(calc_buy2, 13);
calc_func!(calc_sell2, 14);
calc_func!(calc_buy1, 15);
calc_func!(calc_sell1, 16);
calc_func!(calc_pz_beichi, 17);
calc_func!(calc_xd_zs_zd, 18);
calc_func!(calc_bi_zs_edge, 19);
calc_func!(calc_xd_zs_edge, 20);

const FUNC_COUNT: usize = 20;

/// 通达信官方插件协议结构（两字段、packed(1) 无对齐填充）：
/// ```c
/// #pragma pack(1)
/// typedef struct tagPluginTCalcFuncInfo {
///     WORD        nFuncMark;    // 函数编号
///     pPluginFUNC pCallFunc;    // 函数指针
/// } PluginTCalcFuncInfo;
/// ```
/// 布局：32 位 = u16 + fn*(4) = 6 字节；64 位 = u16 + fn*(8) = 10 字节。
/// 【实测依据】chan2zen/rust-chan（Rust 缠论 TDX 插件，选股实测可跑）即用
/// `#[repr(C, packed(1))]` 两字段结构。
/// 【历史教训 v0.1.0-v0.1.2 崩溃根因】非 packed 布局在 mark 后有 2 字节
/// 对齐 padding，TDX 按 packed 步长在 offset+2 读函数指针 → 读到 padding →
/// 跳转非法地址 → 通达信直接退出；catch_unwind 无法拦截（崩在 TDX 进程内）。
#[repr(C, packed(1))]
pub struct PluginTCalcFuncInfo {
    pub n_func_mark: u16,
    pub p_call_func: Option<CalcFunc>,
}

/// 函数表（TDX 只读，末项 mark=0 为终止哨兵）
static FUNC_TABLE: [PluginTCalcFuncInfo; FUNC_COUNT + 1] = [
    PluginTCalcFuncInfo {
        n_func_mark: 1,
        p_call_func: Some(calc_fx_mark),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 2,
        p_call_func: Some(calc_fx_price),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 3,
        p_call_func: Some(calc_bi_mark),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 4,
        p_call_func: Some(calc_bi_price),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 5,
        p_call_func: Some(calc_bi_zs_zg),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 6,
        p_call_func: Some(calc_bi_zs_zd),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 7,
        p_call_func: Some(calc_bi_zs_start),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 8,
        p_call_func: Some(calc_xd_mark),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 9,
        p_call_func: Some(calc_xd_price),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 10,
        p_call_func: Some(calc_xd_zs_zg),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 11,
        p_call_func: Some(calc_buy3),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 12,
        p_call_func: Some(calc_sell3),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 13,
        p_call_func: Some(calc_buy2),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 14,
        p_call_func: Some(calc_sell2),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 15,
        p_call_func: Some(calc_buy1),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 16,
        p_call_func: Some(calc_sell1),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 17,
        p_call_func: Some(calc_pz_beichi),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 18,
        p_call_func: Some(calc_xd_zs_zd),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 19,
        p_call_func: Some(calc_bi_zs_edge),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 20,
        p_call_func: Some(calc_xd_zs_edge),
    },
    PluginTCalcFuncInfo {
        n_func_mark: 0,
        p_call_func: None,
    },
];

/// 通达信插件注册入口：把函数表首地址写回 TDX 传入的二级指针。
///
/// # Safety
///
/// `p_fun` 必须指向一块可写的 `*const PluginTCalcFuncInfo` 存储位置（TDX 分配），
/// 且在本次调用期间有效。为空时返回 0 而不写入。
#[no_mangle]
pub unsafe extern "C" fn RegisterTdxFunc(p_fun: *mut *const PluginTCalcFuncInfo) -> i32 {
    if p_fun.is_null() {
        return 0;
    }
    *p_fun = FUNC_TABLE.as_ptr();
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 结构布局必须与 TDX C 端一致（packed(1)，实测依据 rust-chan）：
    /// 32 位 = u16(2) + fn*(4) = 6 字节；64 位 = u16(2) + fn*(8) = 10 字节。
    /// 字段偏移：mark@0，pCallFunc@2（无对齐填充——padding 是 v0.1.x 崩溃根因）。
    #[test]
    fn tdx_struct_layout() {
        use std::mem::{align_of, offset_of, size_of};
        assert_eq!(
            size_of::<PluginTCalcFuncInfo>(),
            2 + std::mem::size_of::<usize>(),
            "packed(1) 布局被破坏"
        );
        assert_eq!(align_of::<PluginTCalcFuncInfo>(), 1);
        assert_eq!(offset_of!(PluginTCalcFuncInfo, n_func_mark), 0);
        assert_eq!(offset_of!(PluginTCalcFuncInfo, p_call_func), 2);
    }

    /// 函数表完整性：mark 1-20 连续、每个函数指针非空、末项哨兵。
    /// （packed 字段须先 copy 到局部再断言——取 packed 字段引用是 E0793）
    #[test]
    fn tdx_func_table_valid() {
        for (i, info) in FUNC_TABLE.iter().enumerate() {
            let m = info.n_func_mark;
            let f = info.p_call_func;
            if i < FUNC_COUNT {
                assert_eq!(m as usize, i + 1, "mark 连续");
                assert!(f.is_some(), "mark {} 缺函数指针", i + 1);
            } else {
                assert_eq!(m, 0);
                assert!(f.is_none());
            }
        }
    }

    /// RegisterTdxFunc 行为：回写表地址、返回 1；空指针参数返回 0。
    #[test]
    fn tdx_register_behavior() {
        unsafe {
            let mut p: *const PluginTCalcFuncInfo = std::ptr::null();
            assert_eq!(RegisterTdxFunc(&mut p), 1);
            assert_eq!(p, FUNC_TABLE.as_ptr());
            let null_pp: *mut *const PluginTCalcFuncInfo = std::ptr::null_mut();
            assert_eq!(RegisterTdxFunc(null_pp), 0);
        }
    }

    /// 健壮性：模拟 TDX 读表方式（按 C 布局偏移取函数指针）验证可安全取到。
    #[test]
    fn tdx_c_layout_indirect_access() {
        unsafe {
            let mut p: *const PluginTCalcFuncInfo = std::ptr::null();
            RegisterTdxFunc(&mut p);
            let mut i = 0usize;
            loop {
                let info = &*p.add(i);
                let (m, f) = (info.n_func_mark, info.p_call_func);
                if m == 0 {
                    break;
                }
                assert!(f.is_some());
                i += 1;
            }
            assert_eq!(i, FUNC_COUNT);
        }
    }

    /// 健壮性：极端输入下 compute_all 不 panic（新股极短、停牌全 0、
    /// 含 0 段、极值），且输出长度 == bar 数。
    #[test]
    fn compute_all_hostile_inputs() {
        fn check(bars: &[Bar]) {
            let outs = compute_all(bars);
            assert_eq!(outs.data.len(), 20);
            for (m, row) in outs.data.iter().enumerate() {
                assert_eq!(row.len(), bars.len(), "mark {} 输出长度错", m + 1);
                assert!(
                    row.iter().all(|v| v.is_finite()),
                    "mark {} 含非有限值",
                    m + 1
                );
            }
        }
        // 空序列
        check(&[]);
        // 极短序列（1-3 根，新股）
        check(&[Bar {
            ts: 0,
            open: 1.0,
            high: 2.0,
            low: 0.5,
            close: 1.5,
        }]);
        check(&[
            Bar {
                ts: 0,
                open: 1.0,
                high: 2.0,
                low: 0.5,
                close: 1.5,
            },
            Bar {
                ts: 1,
                open: 1.5,
                high: 2.5,
                low: 1.0,
                close: 2.0,
            },
        ]);
        // 全 0（停牌/无数据）
        check(
            &[Bar {
                ts: 0,
                open: 0.0,
                high: 0.0,
                low: 0.0,
                close: 0.0,
            }; 300],
        );
        // 全同值（一字板）
        check(
            &[Bar {
                ts: 0,
                open: 5.0,
                high: 5.0,
                low: 5.0,
                close: 5.0,
            }; 300],
        );
        // 含 0 段 + 正常段混合
        let mut mixed = vec![
            Bar {
                ts: 0,
                open: 0.0,
                high: 0.0,
                low: 0.0,
                close: 0.0
            };
            50
        ];
        for i in 0..400 {
            let base = 10.0 + (i as f64 * 0.13).sin() * 3.0;
            mixed.push(Bar {
                ts: i as i64,
                open: base,
                high: base + 1.0,
                low: base - 1.0,
                close: base + 0.5,
            });
        }
        check(&mixed);
        // 单调数据（无分型/无笔形态）
        let mono: Vec<Bar> = (0..200)
            .map(|i| Bar {
                ts: i,
                open: i as f64,
                high: i as f64 + 1.0,
                low: i as f64 - 1.0,
                close: i as f64,
            })
            .collect();
        check(&mono);
        // 极值
        check(&[
            Bar {
                ts: 0,
                open: 1e-8,
                high: 1e-8,
                low: 1e-8,
                close: 1e-8,
            },
            Bar {
                ts: 1,
                open: 1e10,
                high: 1e12,
                low: 1e-10,
                close: 1e11,
            },
            Bar {
                ts: 2,
                open: 5.0,
                high: 6.0,
                low: 4.0,
                close: 5.0,
            },
        ]);
    }

    /// 端到端：完全模拟 TDX 的调用方式 —— 经函数表取函数指针、传原生
    /// f32 缓冲区调用并写回输出。含 NaN 输入（停牌股）场景验证不崩且输出有限。
    #[test]
    fn tdx_end_to_end_via_func_pointer() {
        unsafe {
            let n = 300usize;
            let mut hi = vec![0f32; n];
            let mut lo = vec![0f32; n];
            let mut cl = vec![0f32; n];
            for i in 0..n {
                let base = 10.0 + (i as f32 * 0.2).sin() * 3.0;
                hi[i] = base + 1.0;
                lo[i] = base - 1.0;
                cl[i] = base;
            }
            let mut p: *const PluginTCalcFuncInfo = std::ptr::null();
            RegisterTdxFunc(&mut p);
            // 按表查找 mark（模拟 TDX 按 TDXDLL1(13,...) 定位函数）
            let mut i = 0usize;
            let f = loop {
                let info = &*p.add(i);
                let (m, fun) = (info.n_func_mark, info.p_call_func);
                if m == 13 {
                    break fun.unwrap();
                }
                i += 1;
            };
            // 正常数据
            let mut out = vec![f32::NAN; n];
            f(
                n as i32,
                out.as_mut_ptr(),
                hi.as_ptr(),
                lo.as_ptr(),
                cl.as_ptr(),
            );
            assert!(out.iter().all(|v| v.is_finite()), "正常数据输出含 NaN");

            // NaN 输入（停牌股/无数据品种）
            let bad = vec![f32::NAN; n];
            let mut out2 = vec![f32::NAN; n];
            f(
                n as i32,
                out2.as_mut_ptr(),
                bad.as_ptr(),
                bad.as_ptr(),
                bad.as_ptr(),
            );
            assert!(out2.iter().all(|v| v.is_finite()), "NaN 输入必须输出有限值");

            // DataLen=0 / 空指针（防御）
            f(0, out2.as_mut_ptr(), hi.as_ptr(), lo.as_ptr(), cl.as_ptr());
            f(
                n as i32,
                std::ptr::null_mut(),
                hi.as_ptr(),
                lo.as_ptr(),
                cl.as_ptr(),
            );
        }
    }

    // ---------------- 入口层（TDX 调用路径）回归测试 ----------------

    /// 三路 f32 原始序列（与 TDX 传入的 HIGH/LOW/CLOSE 同型）
    fn to_raw(bars: &[Bar]) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
        (
            bars.iter().map(|b| b.high as f32).collect(),
            bars.iter().map(|b| b.low as f32).collect(),
            bars.iter().map(|b| b.close as f32).collect(),
        )
    }

    /// 按 mark 从函数表取函数指针（模拟 TDX 按 `TDXDLL1(mark, ...)` 定位）
    fn func_of(mark: u16) -> CalcFunc {
        let f = FUNC_TABLE
            .iter()
            .map(|i| i.p_call_func)
            .zip(FUNC_TABLE.iter().map(|i| i.n_func_mark))
            .find(|(_, m)| *m == mark)
            .map(|(f, _)| f)
            .expect("mark 已注册");
        f.unwrap()
    }

    /// 完全按 TDX 的方式调用：原生 f32 缓冲区进、缓冲区出（初始填 NaN 以暴露漏写）
    unsafe fn call(f: CalcFunc, hi: &[f32], lo: &[f32], cl: &[f32]) -> Vec<f32> {
        let n = hi.len();
        let mut out = vec![f32::NAN; n];
        f(
            n as i32,
            out.as_mut_ptr(),
            hi.as_ptr(),
            lo.as_ptr(),
            cl.as_ptr(),
        );
        out
    }

    /// 确定性合成行情：正弦漂移 + LCG 噪声随机游走（无外部依赖，CI 可复现）
    fn synth_bars(n: usize) -> Vec<Bar> {
        let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rand01 = move || {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((s >> 33) as f64) / ((1u64 << 31) as f64)
        };
        let mut v = Vec::with_capacity(n);
        let mut price = 20.0f64;
        for i in 0..n {
            price += (i as f64 * 0.06).sin() * 0.35 + (rand01() - 0.5) * 0.8;
            let (o, c) = (price, price + (rand01() - 0.5) * 0.6);
            let hi = o.max(c) + rand01() * 0.5;
            let lo = o.min(c) - rand01() * 0.5;
            v.push(Bar {
                ts: i as i64,
                open: o,
                high: hi,
                low: lo,
                close: c,
            });
            price = c;
        }
        v
    }

    /// 占位输出：用首格的 tag 标识条目来源
    fn tagged(tag: f32) -> Outputs {
        Outputs {
            data: vec![vec![tag; 4]],
        }
    }

    /// 【回归】缓存区分性：长度与首末根相同、中间不同的两条序列必须判为不同输入。
    /// （旧键 (长度+首末根哈希) 对此无法区分，会命中过期缓存——A-1 修复的防回归锚点）
    #[test]
    fn cache_distinguishes_inner_changes() {
        let b = synth_bars(300);
        let (hi, lo, cl) = to_raw(&b);
        let mut cache = Cache::new();
        cache.put(&hi, &lo, &cl, tagged(1.0));
        assert_eq!(
            cache.get(&hi, &lo, &cl).map(|e| e.outs.data[0][0]),
            Some(1.0),
            "同一组输入必须命中"
        );
        // 只改中间一根（首末根与长度均不变）
        let mut cl2 = cl.clone();
        cl2[150] += 1.5;
        assert!(cache.get(&hi, &lo, &cl2).is_none(), "中间变化必须判未命中");
        // 三路任一路变化都要能区分
        let mut hi2 = hi.clone();
        hi2[150] += 0.25;
        assert!(cache.get(&hi2, &lo, &cl).is_none());
        let mut lo2 = lo.clone();
        lo2[150] -= 0.25;
        assert!(cache.get(&hi, &lo2, &cl).is_none());
        // 长度不同不命中
        assert!(cache.get(&hi[..299], &lo, &cl).is_none());
    }

    /// 【回归】指纹只负责快速排除：即使指纹相同，输入不同也必须判未命中——
    /// 否则一次哈希碰撞就会把另一组数据的旧结果当命中输出（静默错值）。
    #[test]
    fn cache_hit_requires_bit_identical_input() {
        let b = synth_bars(300);
        let (hi, lo, cl) = to_raw(&b);
        let mut cache = Cache::new();
        cache.put(&hi, &lo, &cl, tagged(7.0));
        let e = cache.get(&hi, &lo, &cl).unwrap();
        // 人为制造「指纹相同」：直接拿条目自己的指纹去比对另一组输入
        let fp = e.fp;
        let mut cl2 = cl.clone();
        cl2[150] += 1.5;
        assert!(!e.matches(&hi, &lo, &cl2, fp));
        assert!(e.matches(&hi, &lo, &cl, fp));
        // 三路拷贝的边界：只改 b 路或 c 路同样能识别
        let mut hi2 = hi.clone();
        hi2[299] += 0.5;
        assert!(!e.matches(&hi2, &lo, &cl, fp));
        let mut lo2 = lo.clone();
        lo2[0] -= 0.5;
        assert!(!e.matches(&hi, &lo2, &cl, fp));
        // +0.0 与 -0.0 输出相同但位不同：按「不同输入」处理（宁可 miss，不冒错值）
        let (z, nz) = (vec![0.0f32; 50], vec![-0.0f32; 50]);
        let mut cache = Cache::new();
        cache.put(&z, &z, &z, tagged(1.0));
        assert!(cache.get(&nz, &z, &z).is_none());
        assert_eq!(cache.get(&z, &z, &z).map(|e| e.outs.data[0][0]), Some(1.0));
    }

    /// 【回归】多槽 LRU：交替喂不同品种互不挤掉；槽满后淘汰最久未用的。
    #[test]
    fn cache_lru_slots() {
        let sets: Vec<_> = (0..7usize).map(|s| to_raw(&synth_bars(200 + s))).collect();
        let tag = |cache: &mut Cache, s: usize| {
            cache
                .get(&sets[s].0, &sets[s].1, &sets[s].2)
                .map(|e| e.outs.data[0][0])
        };
        let mut cache = Cache::new();
        assert!(
            cache.get(&sets[0].0, &sets[0].1, &sets[0].2).is_none(),
            "空缓存"
        );
        for (s, set) in sets.iter().enumerate().take(6) {
            cache.put(&set.0, &set.1, &set.2, tagged(s as f32 + 100.0));
        }
        // 300 根 × 92 B 远小于预算 → 用满 4 槽：最早放入的两组已被淘汰
        assert_eq!(cache.slots.len(), MAX_SLOTS);
        assert_eq!((tag(&mut cache, 0), tag(&mut cache, 1)), (None, None));
        for s in 2..6usize {
            let want = Some(s as f32 + 100.0);
            assert_eq!(tag(&mut cache, s), want);
        }
        // 命中会刷新「最近使用」：再访问一次第 2 组后，最久未用的是第 3 组，
        // 放入第 6 组应淘汰它
        assert_eq!(tag(&mut cache, 2), Some(102.0));
        cache.put(&sets[6].0, &sets[6].1, &sets[6].2, tagged(106.0));
        assert_eq!(tag(&mut cache, 3), None, "应淘汰最久未用的第 3 组");
        assert_eq!(tag(&mut cache, 2), Some(102.0));
        assert_eq!(tag(&mut cache, 6), Some(106.0));
    }

    /// 【回归】槽数按内存预算自适应：单槽超出预算时退回单槽（交替输入会互相替换，
    /// 但结果仍正确——由 tdx_concurrent_calls_are_isolated 覆盖）。
    #[test]
    fn cache_slot_count_follows_memory_budget() {
        let n = CACHE_BUDGET / 92 + 1; // 单槽刚好超出预算
        let (a, b, c) = (vec![10.0f32; n], vec![9.0f32; n], vec![9.5f32; n]);
        let mut cache = Cache::new();
        cache.put(&a, &b, &c, tagged(1.0));
        cache.put(&c, &b, &a, tagged(2.0));
        assert_eq!(cache.slots.len(), 1);
        assert!(cache.get(&a, &b, &c).is_none());
        assert_eq!(cache.get(&c, &b, &a).map(|e| e.outs.data[0][0]), Some(2.0));
    }

    /// 【回归】大块内存申请失败必须是能被 `catch_unwind` 接住的 panic（全零兜底），
    /// 而不是 `Vec` 默认的分配失败 abort——后者会直接带走通达信进程。
    #[test]
    fn allocation_failure_is_a_catchable_panic() {
        // usize::MAX 个元素布局溢出 → try_reserve 确定失败，不需要真的耗尽内存
        assert!(std::panic::catch_unwind(|| chan::reserved::<u8>(usize::MAX)).is_err());
        assert!(std::panic::catch_unwind(|| chan::zeroed(usize::MAX)).is_err());
        // 正常扩容路径不受影响
        let mut v: Vec<u8> = Vec::new();
        chan::push_reserved(&mut v, 7);
        chan::push_reserved(&mut v, 9);
        assert_eq!(v, [7, 9]);
    }

    /// 【回归】非法 bar（NaN/Inf/0/负价）必须剔除，而不是置 0 参与计算。
    ///
    /// 旧实现把非法 bar 置 0 → 价格 0 的 K 线被识别成底分型、挤掉真实低点成为笔端点
    /// （主图笔画到 0 轴、MACD 被 0 收盘价污染出假背驰）。
    /// 不变量：含空洞序列在**有效位置**上的 20 路输出 == 直接去掉该 bar 的输出；
    /// 空洞位置上点标记为 0、中枢上下沿用前值。
    #[test]
    fn tdx_invalid_bar_is_skipped() {
        let bars = synth_bars(600);
        let (hi, lo, cl) = to_raw(&bars);
        let n = hi.len();
        let bads = [0.0f32, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        for k in [0usize, 1, 300, 301, n - 2, n - 1] {
            for bad in bads {
                let mut h2 = hi.clone();
                let mut l2 = lo.clone();
                let mut c2 = cl.clone();
                (h2[k], l2[k], c2[k]) = (bad, bad, bad);
                // 参考：直接去掉第 k 根
                let (mut hr, mut lr, mut cr) = (hi.clone(), lo.clone(), cl.clone());
                hr.remove(k);
                lr.remove(k);
                cr.remove(k);
                unsafe {
                    for m in 1..=20usize {
                        let got = call(func_of(m as u16), &h2, &l2, &c2);
                        let exp = call(func_of(m as u16), &hr, &lr, &cr);
                        assert_eq!(got.len(), n, "输出长度必须等于 DataLen");
                        assert!(got.iter().all(|v| v.is_finite()), "mark {m} 含非有限值");
                        assert!(
                            got[..k] == exp[..k] && got[k + 1..] == exp[k..],
                            "mark {m} k={k} bad={bad}: 空洞前后的输出偏离「去掉该 bar」的参考结果"
                        );
                        let hole = if RANGE_ROWS.contains(&m) && k > 0 {
                            exp[k - 1]
                        } else {
                            0.0
                        };
                        assert_eq!(got[k], hole, "mark {m} k={k} bad={bad}: 空洞位置取值");
                    }
                }
            }
        }
    }

    /// 【回归】数据源把最高/最低写反（HIGH < LOW）时按字段名纠正，不产生「高<低」坏 K 线。
    #[test]
    fn sanitize_swaps_inverted_high_low() {
        let bars = synth_bars(300);
        let (hi, lo, cl) = to_raw(&bars);
        let (normal, idx) = sanitize(&hi, &lo, &cl);
        assert!(idx.is_none(), "全有效序列不应产生下标表");
        let (swapped, _) = sanitize(&lo, &hi, &cl);
        assert_eq!(normal.len(), swapped.len());
        assert!(
            normal
                .iter()
                .zip(swapped.iter())
                .all(|(p, q)| p.high == q.high && p.low == q.low && p.close == q.close),
            "HIGH/LOW 写反应得到相同的有效 K 线"
        );
        assert!(
            normal.iter().all(|b| b.high >= b.low),
            "有效 K 线不得出现 high < low"
        );
    }

    /// 【回归】并发隔离：通达信的界面线程与选股线程可能同时调用 DLL。
    /// 多线程交替喂不同序列，各自结果必须与单线程结果逐位一致（缓存互不串扰）。
    #[test]
    fn tdx_concurrent_calls_are_isolated() {
        let sets: Vec<_> = (0..6usize)
            .map(|s| to_raw(&synth_bars(400 + s * 37)))
            .collect();
        let expected: Vec<Vec<Vec<f32>>> = sets
            .iter()
            .map(|(h, l, c)| unsafe {
                (1..=20).map(|m| call(func_of(m as u16), h, l, c)).collect()
            })
            .collect();
        // A→B→A：换数据再换回来，必须得到与首次相同的结果（缓存替换正确）。
        // 上一步算完 expected 后缓存里是最后一组，这里换回第 0 组 → 必然未命中重算。
        unsafe {
            let again = call(func_of(3), &sets[0].0, &sets[0].1, &sets[0].2);
            assert_eq!(again, expected[0][2]);
        }
        let (sets, expected) = (&sets, &expected);
        std::thread::scope(|scope| {
            for t in 0..8usize {
                scope.spawn(move || {
                    for round in 0..30usize {
                        let s = (round * 5 + t * 3) % sets.len();
                        for m in 1..=20usize {
                            let got = unsafe {
                                call(func_of(m as u16), &sets[s].0, &sets[s].1, &sets[s].2)
                            };
                            assert_eq!(
                                got,
                                expected[s][m - 1],
                                "线程 {t} 第 {round} 轮 mark {m} 的结果被其它线程的缓存串扰"
                            );
                        }
                    }
                });
            }
        });
    }

    /// 【回归】命中路径不回写半截结果：输出缓冲区先被整体覆盖（长度、有限性），
    /// 且连续 20 路调用只有第 1 路重算——用结果一致性代替计时断言。
    #[test]
    fn tdx_hit_path_writes_full_row() {
        let (hi, lo, cl) = to_raw(&synth_bars(500));
        unsafe {
            for m in 1..=20u16 {
                let out = call(func_of(m), &hi, &lo, &cl);
                assert_eq!(out.len(), hi.len());
                assert!(
                    out.iter().all(|v| v.is_finite()),
                    "mark {m} 留下未写入的 NaN"
                );
            }
        }
    }

    fn line(wen: usize, wu: usize, dir_up: bool, wf: f64, uf: f64) -> Line {
        Line {
            wen,
            wu,
            dir_up,
            high: wf.max(uf),
            low: wf.min(uf),
            wen_feat: wf,
            wu_feat: uf,
        }
    }

    /// 【回归】笔端点必须全部输出，含首笔文端（旧实现 `let _ = a;` 丢弃了它）
    #[test]
    fn bi_marks_include_first_endpoint() {
        let bars = synth_bars(600);
        let ks = merge_and_mark(&bars);
        let eps = build_strokes(&bars, &ks);
        assert!(eps.len() >= 6, "合成数据未产出足够笔端点: {}", eps.len());

        let outs = compute_all(&bars);
        let row = &outs.data[mark::BI_MARK - 1];
        let marked = row.iter().filter(|v| **v != 0.0).count();
        assert_eq!(marked, eps.len(), "笔端点未全部输出（首笔文端缺失）");

        let first_bar = ks[eps[0].k].mark_bar;
        assert_eq!(
            row[first_bar],
            if eps[0].top { 1.0 } else { -1.0 },
            "首笔文端未标记"
        );
        assert_eq!(
            outs.data[mark::BI_PRICE - 1][first_bar],
            eps[0].feat as f32,
            "首笔文端价格缺失"
        );
    }

    /// 【回归】笔中枢/线段中枢的起止标记（mark 19/20）必须与中枢区间一致
    #[test]
    fn pivot_edge_marks_match_pivots() {
        let bars = synth_bars(700);
        let outs = compute_all(&bars);
        let ks = merge_and_mark(&bars);
        let eps = build_strokes(&bars, &ks);
        let lines = strokes_to_lines(&ks, &eps);
        let pivots = build_pivots(&lines);

        let edge = &outs.data[mark::BI_ZS_EDGE - 1];
        let starts = edge.iter().filter(|v| **v == 1.0).count();
        assert_eq!(starts, pivots.len(), "笔中枢首根标记数 != 中枢数");
        for p in &pivots {
            let (s, e) = (lines[p.start_li].wen, lines[p.end_li].wu);
            assert_eq!(edge[s], 1.0, "中枢首根未标记: {s}");
            if e > s {
                // 相邻中枢首尾同 bar 时 +1 会覆盖 -1（绘制无影响），此处只要求非 0
                assert_ne!(edge[e], 0.0, "中枢末根未标记: {e}");
            }
        }

        // 线段中枢（标记数必须与中枢数一致；不假设样本一定产出中枢）
        let segs = build_segments(&lines);
        let seg_lines: Vec<Line> = segs
            .iter()
            .map(|s| Line {
                wen: s.wen,
                wu: s.wu,
                dir_up: s.dir_up,
                high: s.wen_feat.max(s.wu_feat),
                low: s.wen_feat.min(s.wu_feat),
                wen_feat: s.wen_feat,
                wu_feat: s.wu_feat,
            })
            .collect();
        let xd_pivots = build_pivots(&seg_lines);
        let xd_edge = &outs.data[mark::XD_ZS_EDGE - 1];
        let xd_starts = xd_edge.iter().filter(|v| **v == 1.0).count();
        assert_eq!(xd_starts, xd_pivots.len(), "线段中枢首根标记数 != 中枢数");
    }

    /// 【回归】三买判定窗口：中枢结束时第 1 笔是「离开笔」、第 2 笔才是「回抽笔」，
    /// 旧实现只查第 1 笔 → 永不触发；现应对齐 rust-chan 检查后 1~2 笔。
    #[test]
    fn buy3_detects_pullback_after_leave_stroke() {
        let hist = vec![0.0f64; 40];
        let pivot = Pivot {
            zg: 10.55,
            zd: 10.05,
            start_li: 0,
            end_li: 2,
            tbs: None,
        };
        let base = vec![
            line(0, 5, true, 10.00, 10.60),
            line(5, 9, false, 10.60, 10.05),
            line(9, 13, true, 10.05, 10.55),
        ];

        // 正例：直查第 2 笔（离开笔 13→17 突破 ZG，回抽笔 17→21 最低 11.00 > ZG）
        let mut ls = base.clone();
        ls.push(line(13, 17, true, 10.50, 11.50));
        ls.push(line(17, 21, false, 11.50, 11.00));
        let mmds = detect_mmds(&ls, std::slice::from_ref(&pivot), &hist);
        assert!(
            mmds.iter().any(|m| m.bar == 21 && m.kind == Mmd::Buy3),
            "三买未在第 2 笔回抽处触发: {:?}",
            mmds
        );

        // 反例：第 1 笔为同向回抽但最低点落回中枢内 → 不应触发
        let mut ls2 = base.clone();
        ls2.push(line(13, 17, false, 10.50, 10.30));
        let mmds2 = detect_mmds(&ls2, std::slice::from_ref(&pivot), &hist);
        assert!(mmds2.is_empty(), "回抽进中枢不应出三买: {:?}", mmds2);

        // 反例：第 1 笔既未离开中枢也未回抽 → 直接终止，不再看第 2 笔
        let mut ls3 = base.clone();
        ls3.push(line(13, 17, true, 10.05, 10.50));
        ls3.push(line(17, 21, false, 10.50, 10.20));
        let mmds3 = detect_mmds(&ls3, std::slice::from_ref(&pivot), &hist);
        assert!(mmds3.is_empty(), "未离开中枢不应出三买: {:?}", mmds3);
    }

    /// 【回归】三卖为三买的镜像（反抽笔最高点 < ZD）
    #[test]
    fn sell3_detects_rebound_after_leave_stroke() {
        let hist = vec![0.0f64; 40];
        let pivot = Pivot {
            zg: 10.55,
            zd: 10.05,
            start_li: 0,
            end_li: 2,
            tbs: None,
        };
        let ls = vec![
            line(0, 5, true, 10.00, 10.60),
            line(5, 9, false, 10.60, 10.05),
            line(9, 13, true, 10.05, 10.55),
            line(13, 17, false, 10.50, 9.00), // 向下离开 ZD
            line(17, 21, true, 9.00, 9.60),   // 反抽最高 9.60 < ZD 10.05
        ];
        let mmds = detect_mmds(&ls, std::slice::from_ref(&pivot), &hist);
        assert!(
            mmds.iter().any(|m| m.bar == 21 && m.kind == Mmd::Sell3),
            "三卖未在第 2 笔反抽处触发: {:?}",
            mmds
        );
    }
}
