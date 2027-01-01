//! chan.rs — 缠论核心（移植自 YuYuKunKun/chanlun.py，口径文档 docs/semantics.md 仅本地保留、不入库）。
//!
//! 批处理实现，以 tests/fixtures/parity_*.json（Python 参考实现输出）为对齐契约：
//! K线合并 → 分型 → 笔 → 笔中枢 → 线段 → 线段中枢 → MACD → 买卖点。
//! 各函数注释标注 chan.py 对应行号。

/// 相对方向（chan.py L1115-1147 `相对方向.分析`）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rel {
    Same,
    Down,
    DownGap,
    DownTouch,
    Up,
    UpGap,
    UpTouch,
    Shun,
    Ni,
}

impl Rel {
    pub fn is_up(self) -> bool {
        matches!(self, Rel::Up | Rel::UpGap | Rel::UpTouch)
    }
    pub fn is_down(self) -> bool {
        matches!(self, Rel::Down | Rel::DownGap | Rel::DownTouch)
    }
    pub fn is_contain(self) -> bool {
        matches!(self, Rel::Shun | Rel::Ni | Rel::Same)
    }
    pub fn is_gap(self) -> bool {
        matches!(self, Rel::UpGap | Rel::DownGap)
    }
}

pub fn rel(ph: f64, pl: f64, ch: f64, cl: f64) -> Rel {
    if ph == ch && pl == cl {
        return Rel::Same;
    }
    if ph > ch && pl > cl {
        if pl == ch {
            Rel::DownTouch
        } else if pl > ch {
            Rel::DownGap
        } else {
            Rel::Down
        }
    } else if ph < ch && pl < cl {
        if ph == cl {
            Rel::UpTouch
        } else if ph < cl {
            Rel::UpGap
        } else {
            Rel::Up
        }
    } else if ph >= ch && pl <= cl {
        Rel::Shun
    } else if ph <= ch && pl >= cl {
        Rel::Ni
    } else {
        // NaN/Infinity 或异常数据 → 视为同向（安全降级，不 panic）
        Rel::Same
    }
}

/// 原始 K 线
#[derive(Clone, Copy, Debug)]
pub struct Bar {
    pub ts: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
}

/// 分型结构（chan.py L1168）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Up,
    Down,
    Top,
    Bottom,
}

/// 缠论K线（chan.py L3199）
#[derive(Clone, Copy, Debug)]
pub struct ChanK {
    /// 原始起始序号
    pub raw_start: usize,
    /// 原始结束序号（每次合并都更新，chan.py `原始结束序号`）
    pub raw_end: usize,
    /// 标的K线序号（仅非"顺"合并时更新，chan.py `标的K线.序号`；
    /// 分型标记与笔/线段端点位置都用它）
    pub mark_bar: usize,
    pub high: f64,
    pub low: f64,
    /// 分型标记终态（含流式语义的右端临时标记）
    pub kind: Option<Kind>,
    /// 分型特征值（顶=高，底=低）
    pub feat: f64,
}

/// 三根缠K的分型判定（chan.py L1191，默认 可以逆序包含=False）
fn triple_kind(l: &ChanK, m: &ChanK, r: &ChanK) -> Option<Kind> {
    let lr = rel(l.high, l.low, m.high, m.low);
    let rr = rel(m.high, m.low, r.high, r.low);
    if lr.is_contain() || rr.is_contain() {
        return None;
    }
    match (lr.is_up(), rr.is_up()) {
        (true, true) => Some(Kind::Up),
        (true, false) => Some(Kind::Top),
        (false, true) => Some(Kind::Bottom),
        (false, false) => Some(Kind::Down),
    }
}

/// 预分配容量；失败时 panic，而不是让 `Vec` 默认的分配失败处理直接 abort。
/// `run_calc` 的 `catch_unwind` 会把 panic 降级成全零输出：百万根级的超长输入在 32 位
/// 通达信里可能申请不到整块内存，宿主进程不该因此退出。
pub(crate) fn reserved<T>(cap: usize) -> Vec<T> {
    let mut v = Vec::new();
    if v.try_reserve_exact(cap).is_err() {
        panic!("chanlun_tdx: 内存不足");
    }
    v
}

/// [`Vec::push`] 的可兜底版本：余量用尽时扩容，失败同样走 panic（见 [`reserved`]）
pub(crate) fn push_reserved<T>(v: &mut Vec<T>, x: T) {
    if v.len() == v.capacity() && v.try_reserve((v.len() / 2).max(64)).is_err() {
        panic!("chanlun_tdx: 内存不足");
    }
    v.push(x);
}

/// 长度 `n` 的零向量（见 [`reserved`]）
pub(crate) fn zeroed(n: usize) -> Vec<f64> {
    let mut v = reserved(n);
    v.resize(n, 0.0);
    v
}

/// K线合并（chan.py L3382 `_兼并`）+ 分型标记终态（L3486-3517）
pub fn merge_and_mark(bars: &[Bar]) -> Vec<ChanK> {
    let mut ks: Vec<ChanK> = reserved(bars.len() / 2 + 8);
    for (i, b) in bars.iter().enumerate() {
        if ks.is_empty() {
            push_reserved(
                &mut ks,
                ChanK {
                    raw_start: i,
                    raw_end: i,
                    mark_bar: i,
                    high: b.high,
                    low: b.low,
                    kind: None,
                    feat: 0.0,
                },
            );
            continue;
        }
        let last = ks.len() - 1;
        let r = rel(ks[last].high, ks[last].low, b.high, b.low);
        if r.is_contain() {
            let prev = (ks.len() >= 2).then(|| (ks[last - 1].high, ks[last - 1].low));
            let mut cur = ks[last];
            merge_contain(&mut cur, prev, b);
            ks[last] = cur;
            // 原始结束序号总是更新；标的K线仅非"顺"时更新（L3420-3425）
            ks[last].raw_end = i;
            if r != Rel::Shun {
                ks[last].mark_bar = i;
            }
        } else {
            let kind = if r.is_down() { Kind::Down } else { Kind::Up };
            push_reserved(
                &mut ks,
                ChanK {
                    raw_start: i,
                    raw_end: i,
                    mark_bar: i,
                    high: b.high,
                    low: b.low,
                    kind: Some(kind),
                    feat: 0.0,
                },
            );
        }
    }
    // 分型标记：逐三元组升序覆盖；右端临时标记规则与流式终态一致（L3494-3512）
    if ks.len() >= 3 {
        for i in 1..ks.len() - 1 {
            let (l, m, r) = (ks[i - 1], ks[i], ks[i + 1]);
            if let Some(k) = triple_kind(&l, &m, &r) {
                ks[i].kind = Some(k);
                ks[i].feat = match k {
                    Kind::Top | Kind::Up => m.high,
                    Kind::Bottom | Kind::Down => m.low,
                };
                let (rk, rf) = match k {
                    Kind::Bottom | Kind::Up => (Kind::Top, r.high),
                    Kind::Top | Kind::Down => (Kind::Bottom, r.low),
                };
                ks[i + 1].kind = Some(rk);
                ks[i + 1].feat = rf;
            }
        }
    }
    ks
}

/// 确认分型（作为"中"被判定的顶/底），供笔使用
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fx {
    /// 缠K序号
    pub k: usize,
    pub top: bool,
    pub feat: f64,
}

pub fn collect_fractals(ks: &[ChanK]) -> Vec<Fx> {
    let mut out = Vec::new();
    if ks.len() < 3 {
        return out;
    }
    for (w, i) in ks.windows(3).zip(1..) {
        match w[1].kind {
            Some(Kind::Top) => out.push(Fx {
                k: i,
                top: true,
                feat: w[1].feat,
            }),
            Some(Kind::Bottom) => out.push(Fx {
                k: i,
                top: false,
                feat: w[1].feat,
            }),
            _ => {}
        }
    }
    // 右端临时分型（chan.py L3504-3517：上/下链会给最后一根缠K赋右端临时标记；
    // L4859-4862 的"跳右"递归可从右端构造分型(左,中,None)，驱动尾笔（有效性=False））
    let last = ks.len() - 1;
    let tmp = match ks[last].kind {
        Some(Kind::Top) => Some(Fx {
            k: last,
            top: true,
            feat: ks[last].feat,
        }),
        Some(Kind::Bottom) => Some(Fx {
            k: last,
            top: false,
            feat: ks[last].feat,
        }),
        _ => None,
    };
    if let Some(f) = tmp {
        if out.last().map(|e| e.k) != Some(f.k) {
            out.push(f);
        }
    }
    out
}

/// 包含关系合并（chan.py L3417-3433）：合并方向由「前前缠K vs 当前缠K」决定，
/// 向下取小、其余取大；`prev` 为前前缠K的高低（当前缠K是首根时为 None，取大）。
/// `merge_and_mark` 与 `stroke_events` 共用这一份，保证流式回放的末根轨迹与批处理终态一致。
#[inline]
fn merge_contain(cur: &mut ChanK, prev: Option<(f64, f64)>, b: &Bar) {
    let take_min = match prev {
        Some((ph, pl)) => rel(ph, pl, cur.high, cur.low).is_down(),
        None => false,
    };
    if take_min {
        cur.high = cur.high.min(b.high);
        cur.low = cur.low.min(b.low);
    } else {
        cur.high = cur.high.max(b.high);
        cur.low = cur.low.max(b.low);
    }
}

/// 分析用分型对象（chan.py `分型`）。`分型模式=True`：结构/特征值/时间戳都是**构造时**的缓存值，
/// 之后缠K继续合并也不会回头改它。于是右端临时分型可能带着「过期」的时间戳（末根吞并新K后
/// 缠K `时间戳` 前移，而序列里旧分型缓存的还是老值），`笔.分析` 里「时间戳相等」与
/// 「是同一根缠K」并不等价，必须分开建模。
#[derive(Clone, Copy)]
struct AFx {
    /// 缠K序号（chan.py `中.序号`）
    k: usize,
    /// 顶=True / 底=False（chan.py `结构`）
    top: bool,
    /// 分型特征值（顶=高，底=低）
    feat: f64,
    /// 构造时 `中.时间戳` 对应的原始K序号（缠K `时间戳` 与 `标的K线` 同步前移，即终态 `mark_bar`）
    ts: usize,
    /// 对象身份（chan.py 用 `is` 判断「临时分型是否被加成序列末元素」）
    id: u64,
}

/// 事件时刻的缠K视图——chan.py 流式分析「此刻」看到的样子：
/// 下标 ≤ `l-2` 的缠K已是终态；`l-1` 带着「中」的分型标记、`l` 带着右端临时标记；
/// 末根 `l` 的高低/时间戳取**实时值**（它还在吞并后续原始K，终态要到之后才定）。
struct Live<'a> {
    ks: &'a [ChanK],
    /// 末根缠K下标
    l: usize,
    /// 末根实时高/低/时间戳
    h: f64,
    lo: f64,
    ts: usize,
    /// `l-1` 上最近一次写入的分型标记（chan.py `中.分型` / `中.分型特征值`）
    mid: Option<(Kind, f64)>,
    /// `l` 上最近一次写入的临时标记（chan.py `右.分型` / `右.分型特征值`）
    tmp: Option<(Kind, f64)>,
    /// 分型对象计数（chan.py 每次 `从缠K序列中获取分型` 都新建对象）
    seq: std::cell::Cell<u64>,
}

impl Live<'_> {
    /// 缠K此刻的高低价（chan.py 分型持有缠K对象引用，读的是当时的值）
    #[inline]
    fn hl(&self, k: usize) -> (f64, f64) {
        if k == self.l {
            (self.h, self.lo)
        } else {
            (self.ks[k].high, self.ks[k].low)
        }
    }

    /// 缠K此刻的时间戳
    #[inline]
    fn ts_of(&self, k: usize) -> usize {
        if k == self.l {
            self.ts
        } else {
            self.ks[k].mark_bar
        }
    }

    /// [a,b] 缠K区间内实际最高(top)/最低(bottom) 的缠K序号（chan.py `_实际高点/_实际低点`）。
    /// py 是「按高/低筛出并列者，再按时间戳升序取首个」（`笔内相同终点取舍=False`）；
    /// 缠K时间戳随下标单调，等价于同值取最早下标。
    fn extreme(&self, a: usize, b: usize, top: bool) -> usize {
        debug_assert!(a <= b);
        let mut best = a;
        for i in a + 1..=b {
            let (ih, il) = self.hl(i);
            let (bh, bl) = self.hl(best);
            if top {
                if ih > bh {
                    best = i;
                }
            } else if il < bl {
                best = i;
            }
        }
        best
    }

    /// 该缠K此刻的分型标记 (是否顶, 特征值)（chan.py `中.分型` / `中.分型特征值`）；
    /// 上/下/未标记 → None，对应 `笔.分析` 入口的「结构不在 (顶, 底) 直接返回」。
    fn mark(&self, k: usize) -> Option<(bool, f64)> {
        let m = if k + 2 <= self.l {
            // 已成终态的缠K：标记不会再变
            self.ks[k].kind.map(|kd| (kd, self.ks[k].feat))
        } else if k + 1 == self.l {
            self.mid
        } else if k == self.l {
            self.tmp
        } else {
            None
        };
        m.filter(|(kd, _)| matches!(kd, Kind::Top | Kind::Bottom))
            .map(|(kd, feat)| (kd == Kind::Top, feat))
    }

    /// 新建分型对象（chan.py `分型.__init__`：缓存此刻的结构/特征值/时间戳）
    fn new_fx(&self, k: usize, top: bool, feat: f64) -> AFx {
        let id = self.seq.get();
        self.seq.set(id + 1);
        AFx {
            k,
            top,
            feat,
            ts: self.ts_of(k),
            id,
        }
    }

    /// chan.py `分型.从缠K序列中获取分型(序列, k)`：以缠K k 为「中」新建分型；
    /// 不带顶/底标记 → None。
    fn fx_at(&self, k: usize) -> Option<AFx> {
        let (top, feat) = self.mark(k)?;
        Some(self.new_fx(k, top, feat))
    }
}

/// 显式栈任务：替代 chan.py 的递归调用（原生深递归会打爆通达信调用线程的栈）。
enum Task {
    /// `笔.分析(分型)`；第二项 = 该分型此刻是否有右缠K（chan.py `分型.右`，false 表示右端形成中）
    Analyze(AFx, bool),
    /// 同型替换路径里 `分析(临时分型@武将)` 返回之后：若它成了序列末元素，则从武将起重放
    AfterTemp { tmp: AFx, wj: usize },
    /// 「修复错过的笔」：从 `next` 根缠K起，把带分型标记、且时间戳晚于序列末元素的K依次分析
    Replay { next: usize },
}

/// 复现 chan.py 的事件流：`观察者.__处理数据` 每投喂一根原始K，`缠论K线.分析` 就用末三根缠K
/// `_构造分型` 判定一次并调用 `笔.分析`：
///   · 中（倒数第二根）被判为顶/底 → 事件是该确认分型（右 = 末根）；
///   · 判为上/下 → 事件位移到右，即末根上的**临时分型**（右=None）；
///   · 其余 → 无事件。
/// 末根每吞并一根原始K都会重新判定：同一分型会被反复投喂（弹出后按新值重新校验），
/// 临时分型取当时的实时高低。
fn stroke_events(bars: &[Bar], ks: &[ChanK], mut sink: impl FnMut(AFx, bool, &Live<'_>)) {
    let mut j = 0usize; // 末根缠K下标
                        // 末根实时状态（chan.py 末根缠K对象：高低/时间戳随吞并在原地变化）
    let mut cur = ChanK {
        raw_start: 0,
        raw_end: 0,
        mark_bar: 0,
        high: f64::NAN,
        low: f64::NAN,
        kind: None,
        feat: 0.0,
    };
    let same = |a: f64, b: f64| (a.is_nan() && b.is_nan()) || a == b;
    for (t, b) in bars.iter().enumerate() {
        let r = rel(cur.high, cur.low, b.high, b.low);
        if t == 0 {
            cur = ChanK {
                raw_start: 0,
                raw_end: 0,
                mark_bar: 0,
                high: b.high,
                low: b.low,
                kind: None,
                feat: 0.0,
            };
            continue;
        }
        if r.is_contain() {
            let prev = (j >= 1).then(|| (ks[j - 1].high, ks[j - 1].low));
            merge_contain(&mut cur, prev, b);
            // 与 merge_and_mark 一致：原始结束序号总是更新，标的K线/时间戳仅非「顺」合并时前移
            cur.raw_end = t;
            if r != Rel::Shun {
                cur.mark_bar = t;
            }
        } else {
            // 上一根末根从此定型：回放的实时值必须与批处理终态一致
            debug_assert!(
                j < ks.len()
                    && same(cur.high, ks[j].high)
                    && same(cur.low, ks[j].low)
                    && cur.mark_bar == ks[j].mark_bar
                    && cur.raw_end == ks[j].raw_end
            );
            j += 1;
            cur = ChanK {
                raw_start: t,
                raw_end: t,
                mark_bar: t,
                high: b.high,
                low: b.low,
                kind: None,
                feat: 0.0,
            };
        }
        if j < 2 || j >= ks.len() {
            continue;
        }
        // chan.py `_构造分型`：无条件写回「中」的标记，并给「右」一个临时标记。
        // 事件只在本次判定产出顶/底/上/下时发生，所以两个标记都只需保留本根K线上的值。
        let mut mid: Option<(Kind, f64)> = None;
        let mut tmp: Option<(Kind, f64)> = None;
        if let Some(k) = triple_kind(&ks[j - 2], &ks[j - 1], &cur) {
            mid = Some(match k {
                Kind::Top | Kind::Up => (k, ks[j - 1].high),
                Kind::Bottom | Kind::Down => (k, ks[j - 1].low),
            });
            tmp = Some(match k {
                Kind::Bottom | Kind::Up => (Kind::Top, cur.high),
                Kind::Top | Kind::Down => (Kind::Bottom, cur.low),
            });
        }
        let live = Live {
            ks,
            l: j,
            h: cur.high,
            lo: cur.low,
            ts: cur.mark_bar,
            mid,
            tmp,
            seq: std::cell::Cell::new(0),
        };
        let ev = match mid {
            Some((Kind::Top, feat)) => Some((live.new_fx(j - 1, true, feat), true)),
            Some((Kind::Bottom, feat)) => Some((live.new_fx(j - 1, false, feat), true)),
            Some((Kind::Up, _)) | Some((Kind::Down, _)) => {
                // 上/下：返回位移分型 分型(中=右, 右=None)
                tmp.map(|(kd, feat)| (live.new_fx(j, kd == Kind::Top, feat), false))
            }
            None => None,
        };
        if let Some((f, has_right)) = ev {
            sink(f, has_right, &live);
        }
    }
}

/// 每根K线允许的分析任务数上限。实测合成行情每根K线约 2.1 个分析任务
///（10 万根 ≈ 21 万个，tests/perf.rs 以 8 个/根 设护栏），256 留了两个数量级余量。
const TASKS_PER_BAR: usize = 256;

/// 笔端点划分：chan.py `笔.分析` 的逐行直译（移植时 L4772；上游 2026-12 版 L5071）。
/// 默认配置：笔内元素数量=5、笔弱化=False、笔次级成笔=False、笔内相同终点取舍=False、
/// 笔内起始分型包含整笔=False、笔内原始K线包含整笔=False。
///
/// 返回完整笔端点序列（chan.py `分型序列`），相邻两点即一笔。
///
/// ## 为什么是「事件流 + 显式栈」而不是「终态分型各过一遍」
///
/// chan.py 是流式的：右端临时分型会作为事件进分析（可能弹掉上一端点），同一根K被反复投喂时
/// 先弹出再按新值重新校验（右=None 的形成中分型不进空序列）。按终态分型做单遍扫描只能近似
/// 这套递归。旧的回放式近似在 parity 夹具（600~800 根）上全对，在 2 万根随机序列上却与
/// chan.py 笔端点 **0/15 一致**；差异与长度无关（oracle 夹具 35 例中 18 例不同，300 根的
/// 随机序列也有约四成不同）。其中「跳右」写成 `jump(f.k+2)`，会永久跳过 `f.k+1` 上的分型，
/// 一旦它是区间真实极值，后续同侧分型的终点校验全部失败，陷入二次方级活锁：实测 2 万根
/// 要迭代 4994 万次，约 0.4% 的随机序列会撞迭代上限，`break` 返回被截断的笔序列
///（175 笔，chan.py 为 454 笔）。回归用例见 tests/oracle.rs。
pub fn build_strokes(bars: &[Bar], ks: &[ChanK]) -> Vec<Fx> {
    // 任务数上限与输入规模成正比。超限意味着数据走进了 chan.py 自身也会 RecursionError 的
    // 病态路径：panic 交给 run_calc 的 catch_unwind 接住输出全零（fail-safe），而不是像旧实现
    // 那样 `break` 返回被截断的笔序列（下游中枢/买卖点全是「看起来正常」的错值）。
    let cap = bars
        .len()
        .saturating_mul(TASKS_PER_BAR)
        .saturating_add(1_000);
    build_strokes_with_limit(bars, ks, cap).unwrap_or_else(|| {
        panic!(
            "build_strokes: 分析任务数超过上限 {cap}（{} 根K线，{} 根缠K）",
            bars.len(),
            ks.len()
        )
    })
}

/// [`build_strokes`] 的可限额版本：分析任务数超过 `max_tasks` 返回 `None`（供测试验证护栏）。
pub fn build_strokes_with_limit(bars: &[Bar], ks: &[ChanK], max_tasks: usize) -> Option<Vec<Fx>> {
    /// 成笔最低缠K数（chan.py `笔内元素数量`；笔弱化=False 时 `_获取缠K数量` 即区间缠K数）
    const MIN_K: usize = 5;
    let mut eps: Vec<AFx> = Vec::new(); // chan.py `分型序列`
    let mut stack: Vec<Task> = Vec::new();
    let mut tasks = 0usize;
    let mut over = false;
    stroke_events(bars, ks, |f, has_right, live| {
        if over {
            return;
        }
        stack.push(Task::Analyze(f, has_right));
        while let Some(task) = stack.pop() {
            tasks += 1;
            if tasks > max_tasks {
                over = true;
                break;
            }
            match task {
                // ---- 笔.分析(当前分型)：入口已保证结构为顶/底 ----
                Task::Analyze(f, has_right) => {
                    if eps.is_empty() {
                        // A14：形成中分型（右=None）不进空序列
                        if has_right {
                            eps.push(f);
                        }
                        continue;
                    }
                    let mut l = eps[eps.len() - 1];
                    if l.ts == f.ts {
                        // 末元素与当前分型时间戳相同（同一根缠K被再次投喂）：弹出；
                        // 序列已空则同上，否则用弹出后的新末元素继续处理当前分型
                        eps.pop(); // _弹出旧笔
                        if eps.is_empty() {
                            if has_right {
                                eps.push(f); // 分型.向序列中添加
                            }
                            continue;
                        }
                        l = eps[eps.len() - 1];
                    }
                    if l.ts > f.ts && l.k > f.k + 1 {
                        continue; // 时序错误：丢弃（只会来自重放）
                    }
                    // 基础序列 = 截取(末元素.中, 当前分型.中)；当前分型在末元素之前时截取为空
                    let span = if f.k >= l.k { f.k - l.k + 1 } else { 0 };
                    if l.top != f.top {
                        // ---- 异型 ----
                        if span >= MIN_K {
                            // 起点校验（文官）：区间内同型实际极值不是起点 → 先分析它，再重试当前分型
                            let wen = live.extreme(l.k, f.k, l.top);
                            if wen != l.k {
                                match live.fx_at(wen) {
                                    Some(tmp) => {
                                        stack.push(Task::Analyze(f, has_right));
                                        stack.push(Task::Analyze(tmp, wen < live.l));
                                    }
                                    // py 此处是 assert（极值K必然带同型标记）；防御性退化为只重试当前分型
                                    None => stack.push(Task::Analyze(f, has_right)),
                                }
                                continue;
                            }
                            // 终点校验（武将）：当前分型须为区间实际反极值（同值取最早），且方向匹配
                            let wj = live.extreme(l.k, f.k, f.top);
                            let (lh, ll) = live.hl(l.k);
                            let (fh, fl) = live.hl(f.k);
                            let rr = rel(lh, ll, fh, fl);
                            let dir_ok = if f.top { rr.is_up() } else { rr.is_down() };
                            if dir_ok && wj == f.k {
                                eps.push(f); // _添加新笔
                            }
                            // 否则丢弃当前分型（笔次级成笔=False，无后续动作）
                        } else if has_right {
                            // 跨度不足（含基础序列为空）→「跳右」：以 当前分型.右（缠K f.k+1）
                            // 为中心的分型递归一次
                            if let Some(t) = live.fx_at(f.k + 1) {
                                stack.push(Task::Analyze(t, f.k + 1 < live.l));
                            }
                        }
                    } else {
                        // ---- 同型 ----
                        let more = if l.top {
                            l.feat < f.feat
                        } else {
                            l.feat > f.feat
                        };
                        if more {
                            // 更极值 → 弹出，再分析区间反极值（武将）上的临时分型
                            eps.pop(); // _弹出旧笔
                                       // 截取为空时 py 在 `_实际高点/_实际低点` 上 IndexError；
                                       // 正常数据不可达，按无临时分型处理
                            let temp = (l.k <= f.k).then(|| {
                                let wj = live.extreme(l.k, f.k, !l.top);
                                live.fx_at(wj).map(|tmp| (tmp, wj))
                            });
                            if eps.is_empty() {
                                eps.push(f); // 分型.向序列中添加（不看右端）
                            } else {
                                match temp.flatten() {
                                    Some((tmp, wj)) => {
                                        stack.push(Task::Analyze(f, has_right));
                                        stack.push(Task::AfterTemp { tmp, wj });
                                        stack.push(Task::Analyze(tmp, wj < live.l));
                                    }
                                    // 武将不带顶/底标记 → 分析立即返回，不算「加成末元素」，无重放
                                    None => stack.push(Task::Analyze(f, has_right)),
                                }
                            }
                        }
                        // 不更极值 → 忽略
                    }
                }
                // 分析(临时分型@武将) 返回：仅当它被加成序列末元素才重放（chan.py `is` 同一对象）
                Task::AfterTemp { tmp, wj } => {
                    if eps.last().map(|e| e.id) == Some(tmp.id) {
                        stack.push(Task::Replay { next: wj });
                    }
                }
                Task::Replay { next } => {
                    let mut ck = next;
                    // chan.py 遍历到「此刻」缠K序列的末尾；超出末根缠K的K还不存在，
                    // 必须按 live.l 截断——按终态 ks.len() 扫会退化成每根K线 O(n) 的空转
                    while ck <= live.l {
                        if live.mark(ck).is_some() {
                            match eps.last() {
                                // py 在序列已空时取 分型序列[-1] 会 IndexError；正常数据不可达，防御性终止重放
                                None => break,
                                Some(e) if e.ts < live.ts_of(ck) => {
                                    if let Some(t) = live.fx_at(ck) {
                                        stack.push(Task::Replay { next: ck + 1 });
                                        stack.push(Task::Analyze(t, ck < live.l));
                                    }
                                    break;
                                }
                                Some(_) => {}
                            }
                        }
                        ck += 1;
                    }
                }
            }
        }
    });
    if over {
        None
    } else {
        Some(
            eps.into_iter()
                .map(|e| Fx {
                    k: e.k,
                    top: e.top,
                    feat: e.feat,
                })
                .collect(),
        )
    }
}

/// 虚线（笔/线段共用；chan.py L3770 `虚线`）
#[derive(Clone, Copy, Debug)]
pub struct Line {
    /// 文端原始 bar（文.中.标的K线.序号 = 缠K.raw_end）
    pub wen: usize,
    /// 武端原始 bar
    pub wu: usize,
    pub dir_up: bool,
    pub high: f64,
    pub low: f64,
    pub wen_feat: f64,
    pub wu_feat: f64,
}

pub fn strokes_to_lines(ks: &[ChanK], eps: &[Fx]) -> Vec<Line> {
    let mut out = Vec::new();
    for w in eps.windows(2) {
        let (a, b) = (w[0], w[1]);
        out.push(Line {
            wen: ks[a.k].mark_bar,
            wu: ks[b.k].mark_bar,
            dir_up: b.top,
            high: a.feat.max(b.feat),
            low: a.feat.min(b.feat),
            wen_feat: a.feat,
            wu_feat: b.feat,
        });
    }
    out
}

/// 中枢（chan.py L6513 `中枢` + L6889 `中枢.分析`）
#[derive(Clone, Debug)]
pub struct Pivot {
    /// 上沿 = 前三线高点最小值
    pub zg: f64,
    /// 下沿 = 前三线低点最大值
    pub zd: f64,
    /// 基础序列的线下标区间 [start_li, end_li]（闭）
    pub start_li: usize,
    pub end_li: usize,
    /// 第三买卖线（线下标）
    pub tbs: Option<usize>,
}

fn pivot_zg_zd(lines: &[Line], a: usize) -> (f64, f64) {
    let zg = lines[a].high.min(lines[a + 1].high).min(lines[a + 2].high);
    let zd = lines[a].low.max(lines[a + 1].low).max(lines[a + 2].low);
    (zg, zd)
}

/// 基础检查（L6803）：左vs右 关系 ∈ {向上,向下,顺,逆,同}（排除缺口与衔接）
fn pivot_base_ok(lines: &[Line], a: usize) -> bool {
    matches!(
        rel(
            lines[a].high,
            lines[a].low,
            lines[a + 2].high,
            lines[a + 2].low
        ),
        Rel::Up | Rel::Down | Rel::Shun | Rel::Ni | Rel::Same
    )
}

/// 中枢批处理主流程（L6889-6955）
pub fn build_pivots(lines: &[Line]) -> Vec<Pivot> {
    let n = lines.len();
    if n < 3 {
        return vec![];
    }
    // 1) 首个中枢（L6904-6922）
    let mut first: Option<(usize, f64, f64)> = None;
    'outer: for i in 1..n - 1 {
        if !pivot_base_ok(lines, i - 1) {
            continue;
        }
        if i - 1 == 0 {
            continue; // 跳过首部
        }
        if i >= 2 {
            // 同向进入跳过（L6912-6917）
            let r = rel(
                lines[i - 2].high,
                lines[i - 2].low,
                lines[i - 1].high,
                lines[i - 1].low,
            );
            if (r.is_up() && lines[i - 1].dir_up) || (r.is_down() && !lines[i - 1].dir_up) {
                continue 'outer;
            }
        }
        let (zg, zd) = pivot_zg_zd(lines, i - 1);
        first = Some((i - 1, zg, zd));
        break;
    }
    let (mut cur_start, mut cur_zg, mut cur_zd) = match first {
        Some(x) => x,
        None => return vec![],
    };
    let mut cur_end = cur_start + 2;
    let mut pivots: Vec<Pivot> = Vec::new();
    let mut buf: Vec<usize> = Vec::new();
    let mut tbs: Option<usize> = None;
    let mut j = cur_end + 1;
    while j < n {
        let l = lines[j];
        let r = rel(cur_zg, cur_zd, l.high, l.low);
        if r.is_gap() {
            // 缺口 → 缓冲；与中枢末线连续的首条缺口线 = 第三买卖线（L6934-6939）
            if tbs.is_none() && buf.is_empty() && j == cur_end + 1 {
                tbs = Some(j);
            }
            buf.push(j);
        } else if buf.is_empty() {
            cur_end = j; // 延伸（L6943）
        } else {
            buf.push(j);
        }
        // 缓冲成枢（L6947-6954）
        while buf.len() >= 3 {
            let want_up = !lines[cur_end].dir_up;
            let mut found = None;
            for t in 1..buf.len() - 1 {
                let a = buf[t - 1];
                if !pivot_base_ok(lines, a) {
                    continue;
                }
                if lines[a].dir_up == want_up {
                    found = Some(a);
                    break;
                }
            }
            match found {
                Some(a) => {
                    pivots.push(Pivot {
                        zg: cur_zg,
                        zd: cur_zd,
                        start_li: cur_start,
                        end_li: cur_end,
                        tbs,
                    });
                    let (zg, zd) = pivot_zg_zd(lines, a);
                    cur_start = a;
                    cur_end = a + 2;
                    cur_zg = zg;
                    cur_zd = zd;
                    tbs = None;
                    buf.clear(); // L6954
                }
                None => {
                    buf.remove(0);
                }
            }
        }
        j += 1;
    }
    pivots.push(Pivot {
        zg: cur_zg,
        zd: cur_zd,
        start_li: cur_start,
        end_li: cur_end,
        tbs,
    });
    pivots
}

/// 特征元素（chan.py L4997 `线段特征`；高低取值口径 L5052-5098）
#[derive(Clone, Debug)]
struct FeatElem {
    /// 成员首/末笔下标（闭）
    first_bi: usize,
    last_bi: usize,
    high: f64,
    low: f64,
    /// 文端特征值与所在笔：向上段=簇内最高顶（同值取时间晚者 L5061）；向下段=最低底（同值取时间早者）
    wen_feat: f64,
    wen_bi: usize,
}

fn elem_from(bis: &[Line], dir_up: bool, members: &[usize]) -> FeatElem {
    // 向上段特征簇整体取 max（高低都取簇内最大），向下段整体取 min（chan.py L5052-5098：
    // 向上取高高中的最大 / 向下取低低中的最小）
    let (mut high, mut low) = if dir_up {
        (f64::NEG_INFINITY, f64::NEG_INFINITY)
    } else {
        (f64::INFINITY, f64::INFINITY)
    };
    let mut wen_feat = if dir_up {
        f64::NEG_INFINITY
    } else {
        f64::INFINITY
    };
    let mut wen_bi = members[0];
    for &bi in members {
        let b = &bis[bi];
        // dir_up 时成员是下行笔：起点=顶(wen_feat)、终点=底(wu_feat)；
        // !dir_up 时成员是上行笔：起点=底(wen_feat)、终点=顶(wu_feat)。
        let (start_feat, end_feat) = (b.wen_feat, b.wu_feat);
        if dir_up {
            high = high.max(start_feat);
            low = low.max(end_feat);
            if start_feat > wen_feat {
                wen_feat = start_feat;
                wen_bi = bi;
            }
        } else {
            high = high.min(end_feat);
            low = low.min(start_feat);
            if start_feat < wen_feat {
                wen_feat = start_feat;
                wen_bi = bi;
            }
        }
    }
    FeatElem {
        first_bi: members[0],
        last_bi: members[members.len() - 1],
        high,
        low,
        wen_feat,
        wen_bi,
    }
}

/// 特征范围分型判定（L5162/5198：可以逆序包含=True，忽视顺序包含=True）
fn triple_kind_ranges(l: &FeatElem, m: &FeatElem, r: &FeatElem) -> Option<Kind> {
    let lr = rel(l.high, l.low, m.high, m.low);
    let rr = rel(m.high, m.low, r.high, r.low);
    match (lr, rr) {
        (a, b) if a.is_up() && b.is_up() => Some(Kind::Up),
        (a, b) if a.is_up() && b.is_down() => Some(Kind::Top),
        (a, b) if a.is_down() && b.is_up() => Some(Kind::Bottom),
        (a, b) if a.is_down() && b.is_down() => Some(Kind::Down),
        (Rel::Ni, b) if b.is_up() => Some(Kind::Bottom),
        (Rel::Ni, b) if b.is_down() => Some(Kind::Top),
        (a, Rel::Ni) if a.is_up() => Some(Kind::Up),
        (a, Rel::Ni) if a.is_down() => Some(Kind::Down),
        _ => None,
    }
}

/// 特征序列分析结果（feats 为函数内部工作状态，不对外暴露）
struct FeatScan {
    /// 末三特征构成终止分型时的（终点笔, 下一特征左/中间隔缺口）
    terminated: Option<(usize, bool, usize)>,
}

/// 特征序列静态分析（L5135-5187）+ 逐笔终止检查（L5314-5330/L5419-5421）
/// 流式语义：每根笔处理（同向→可能分型替换；反向→合并/新建）后，
/// 立即检查末三特征是否构成终止分型（向上段=顶，向下段=底）。
/// `view` = 参与扫描的笔下标区间（半开，按值传入，不分配）。
fn scan_features(
    bis: &[Line],
    view: std::ops::Range<usize>,
    dir_up: bool,
    prev_gap: bool,
) -> FeatScan {
    let mut feats: Vec<FeatElem> = Vec::new();
    let mut terminated: Option<(usize, bool, usize)> = None;
    let merge_ni = prev_gap; // 老阳/老阴 且未开"忽视"开关（L5145-5150）
    for bi in view {
        let b = &bis[bi];
        if b.dir_up == dir_up {
            // 同向笔：分型替换检查（L5155-5172），特征序列<3 时直接跳过。
            // 替换吞掉末两特征 → 此前的终止判定失效（终止分型的"中/右"被吞）。
            if feats.len() >= 3 {
                let n = feats.len();
                let k = triple_kind_ranges(&feats[n - 3], &feats[n - 2], &feats[n - 1]);
                let hit = match (dir_up, k) {
                    (true, Some(Kind::Top)) => b.high > feats[n - 2].high,
                    (false, Some(Kind::Bottom)) => b.low < feats[n - 2].low,
                    _ => false,
                };
                if hit {
                    let n = feats.len();
                    let mid = feats[n - 2].clone();
                    let right = feats[n - 1].clone();
                    let (fh, fl) = fake_range(bis, mid.first_bi, right.last_bi);
                    feats.pop();
                    feats.pop();
                    feats.push(FeatElem {
                        first_bi: mid.first_bi,
                        last_bi: right.last_bi,
                        high: fh,
                        low: fl,
                        wen_feat: fh,
                        wen_bi: mid.first_bi,
                    });
                    // 替换吞掉终止分型的中/右 → 撤销终止
                    if let Some((tbi, _, _)) = terminated {
                        if tbi >= mid.first_bi {
                            terminated = None;
                        }
                    }
                }
            }
        } else {
            // 反向笔 → 合并或新建特征（L5176-5185）
            match feats.last_mut() {
                None => feats.push(elem_from(bis, dir_up, &[bi])),
                Some(prev) => {
                    let r = rel(prev.high, prev.low, b.high, b.low);
                    if r == Rel::Shun || r == Rel::Same || (merge_ni && r == Rel::Ni) {
                        prev.last_bi = bi;
                        let (start_feat, end_feat) = (b.wen_feat, b.wu_feat);
                        if dir_up {
                            prev.high = prev.high.max(start_feat);
                            prev.low = prev.low.max(end_feat);
                            if start_feat > prev.wen_feat {
                                prev.wen_feat = start_feat;
                                prev.wen_bi = bi;
                            }
                        } else {
                            prev.high = prev.high.min(end_feat);
                            prev.low = prev.low.min(start_feat);
                            if start_feat < prev.wen_feat {
                                prev.wen_feat = start_feat;
                                prev.wen_bi = bi;
                            }
                        }
                    } else {
                        feats.push(elem_from(bis, dir_up, &[bi]));
                    }
                }
            }
            // 终止检查：反向笔处理后判定末三特征是否构成终止分型
            if terminated.is_none() && feats.len() >= 3 {
                let n = feats.len();
                let k = triple_kind_ranges(&feats[n - 3], &feats[n - 2], &feats[n - 1]);
                let hit = matches!(
                    (dir_up, k),
                    (true, Some(Kind::Top)) | (false, Some(Kind::Bottom))
                );
                if hit {
                    let gap = rel(
                        feats[n - 3].high,
                        feats[n - 3].low,
                        feats[n - 2].high,
                        feats[n - 2].low,
                    )
                    .is_gap();
                    terminated = Some((feats[n - 1].last_bi, gap, feats[n - 2].wen_bi));
                }
            }
            if terminated.is_some() {
                break;
            }
        }
    }
    FeatScan { terminated }
}

/// fake 元素范围（L5166-5170）：小号.文 → 大号.武
fn fake_range(bis: &[Line], first_bi: usize, last_bi: usize) -> (f64, f64) {
    // 文端特征与武端特征与段方向无关（文=起点值，武=终点值），高低直接取端点极值
    let (start, end) = (bis[first_bi].wen_feat, bis[last_bi].wu_feat);
    (start.max(end), start.min(end))
}

/// 线段（chan.py L5236 `线段`，批处理等价）
#[derive(Clone, Debug)]
pub struct Segment {
    pub dir_up: bool,
    /// 文/武端原始 bar 与特征值（武 = 终止特征中元素的文端）
    pub wen: usize,
    pub wu: usize,
    pub wen_feat: f64,
    pub wu_feat: f64,
    /// 包含的笔下标区间 [start_bi, end_bi]（闭）
    pub start_bi: usize,
    pub end_bi: usize,
}

pub fn build_segments(bis: &[Line]) -> Vec<Segment> {
    let mut segs: Vec<Segment> = Vec::new();
    let n = bis.len();
    if n < 3 {
        return segs;
    }
    // 首段创建（chan.py L5994-6004）：从 笔序列[1..n-2] 找首个满足 _基础判断 的三笔组
    // （连续、左中/中右均包含、左vs右关系∈{向上,向下} 且与左笔方向一致）
    let mut start = usize::MAX;
    for i in 1..n - 1 {
        let (l, m, r) = (&bis[i - 1], &bis[i], &bis[i + 1]);
        let lm = rel(l.high, l.low, m.high, m.low);
        let mr = rel(m.high, m.low, r.high, r.low);
        if !lm.is_contain() || !mr.is_contain() {
            continue;
        }
        let lr = rel(l.high, l.low, r.high, r.low);
        let ok = (l.dir_up && lr.is_up()) || (!l.dir_up && lr.is_down());
        if ok {
            start = i - 1;
            break;
        }
    }
    if start == usize::MAX {
        return segs;
    }
    let mut i = start; // 新段起始笔（= 上段终止"中"元素的文端笔，与上段共享端点 bar）
    let mut feat_from = start; // 特征扫描起点（L5414：前一结束位置-1）
    let mut prev_gap = false;
    // 前进性保险：i 每轮至少 +1（由 mid_wen > i 保证），正常最多 n 轮。
    // 无限循环会无限 push Segment → OOM abort，catch_unwind 拦不住（TDX 直接退出）。
    let mut loop_guard = 0usize;
    while i < n {
        loop_guard += 1;
        if loop_guard > n + 4 {
            break; // 理论不可达：防御异常数据形态
        }
        // 首段方向 = 首笔方向；后续段起点笔的方向即新段方向（L6076-6077 分割序列的后序列）
        let dir_up = bis[i].dir_up;
        let scan = scan_features(bis, feat_from..bis.len(), dir_up, prev_gap);
        match scan.terminated {
            // 终止笔为序列最后一笔时，其右特征不完整（右端临时分型所致），不构成有效终止；
            // mid_wen 必须 > i（前进性）：否则 i = mid_wen 后 view 不变 → 死循环。
            Some((end_bi, gap, mid_wen)) if end_bi > i && end_bi < n - 1 && mid_wen > i => {
                // 终止分型"中"元素的 bar（py: 武 = 特征分型"中".文.中.标的K线.序号）
                // - down 段被底分型终止：底分型中间 = 谷底 = 上行笔的文端（底）
                // - up 段被顶分型终止：顶分型中间 = 峰顶 = 下行笔的文端（顶）
                // 两种情况都取 wen 端
                let (wu_bar, wu_v) = (bis[mid_wen].wen, bis[mid_wen].wen_feat);
                segs.push(Segment {
                    dir_up,
                    wen: bis[i].wen,
                    wu: wu_bar,
                    wen_feat: bis[i].wen_feat,
                    wu_feat: wu_v,
                    start_bi: i,
                    end_bi,
                });
                // 四象传递：上段已是老阳/老阴链 → 新段前一缺口重置
                prev_gap = if prev_gap { false } else { gap };
                feat_from = i; // 特征分析输入 = 新段基础序列本身
                i = mid_wen;
            }
            _ => {
                // 尾段（未终结）：武=极值端
                let mut best = i;
                for k in i..bis.len() {
                    let (v, bv) = (bis[k].wu_feat, bis[best].wu_feat);
                    if (dir_up && v > bv) || (!dir_up && v < bv) {
                        best = k;
                    }
                }
                // 缺口突破修正（chan.py L5698-5754 的批处理等价）：
                // 末段方向与突破笔反向、末段处于老阳/老阴链（其起点特征间隔有缺口）、
                // 且反向笔突破前段终点方向的极值 → 撤销末段并入前段，前段延至突破极值处。
                // 例：zigzag (459,524)+(524,568) → bi32 低 117.34 无突破……实际突破=bi32?
                // py 日志确认触发=缺口突破：段(524,568) 老阴、反向笔(591→599) 高 133.67>段高 133.52。
                let mut merged_ok = false;
                if segs.len() >= 2 && prev_gap {
                    // 前段处于老阳/老阴链：其产生时继承的终止间隔缺口 = prev_gap
                    let Some(prev) = segs.last() else { break };
                    // L5728：老阳(向上段)→反向笔低点破段低；老阴(向下段)→反向笔高点破段高
                    let prev_high = prev.wen_feat.max(prev.wu_feat);
                    let prev_low = prev.wen_feat.min(prev.wu_feat);
                    // 突破笔 = 未终结段内（i..=best）与末段方向反向、突破末段端点极值的笔
                    // （chan.py 逐笔处理时的"当前虚线"= 段基础序列的最新笔）
                    let breakthrough = (i..=best).any(|k| {
                        let l = &bis[k];
                        if prev.dir_up {
                            !l.dir_up && l.low < prev_low
                        } else {
                            l.dir_up && l.high > prev_high
                        }
                    });
                    if breakthrough {
                        // 重扫前段起点：合并后不得出现更晚的新终止（否则前段原终止有效，非突破）
                        let new_term =
                            scan_features(bis, prev.start_bi..bis.len(), prev.dir_up, false)
                                .terminated;
                        let prev_still_valid = match new_term {
                            Some((chk_end, _, _)) => {
                                chk_end > prev.end_bi && chk_end < bis.len() - 1
                            }
                            None => false,
                        };
                        if !prev_still_valid {
                            // 前段基础序列 += 被撤段基础序列，重新刷新（L5742-5753）
                            let Some(popped) = segs.pop() else { break };
                            let new_start = popped.start_bi;
                            let new_dir = popped.dir_up;
                            // 合并后的段终点 = 段方向上的极值端（在突破笔之前）——
                            // py 语义：前段基础序列 += 被撤段基础序列，武随极值刷新（L5284 武斗）。
                            // 突破笔(反向) 不改变方向极值，故终点 = 到突破笔文端前的方向极值。
                            let mut bk = new_start;
                            for k in new_start..bis.len() {
                                let (v, bv) = (bis[k].wu_feat, bis[bk].wu_feat);
                                if (new_dir && v > bv) || (!new_dir && v < bv) {
                                    bk = k;
                                }
                            }
                            segs.push(Segment {
                                dir_up: new_dir,
                                wen: bis[new_start].wen,
                                wu: bis[bk].wu,
                                wen_feat: bis[new_start].wen_feat,
                                wu_feat: bis[bk].wu_feat,
                                start_bi: new_start,
                                end_bi: bis.len() - 1,
                            });
                            merged_ok = true;
                        }
                        // 原终止仍成立 → 不合并，按正常尾段处理（落到下方 !merged_ok 分支）
                    }
                }
                if !merged_ok {
                    segs.push(Segment {
                        dir_up,
                        wen: bis[i].wen,
                        wu: bis[best].wu,
                        wen_feat: bis[i].wen_feat,
                        wu_feat: bis[best].wu_feat,
                        start_bi: i,
                        end_bi: bis.len() - 1,
                    });
                }
                break;
            }
        }
    }
    segs
}

/// MACD（chan.py L1441 `增量计算` 精确口径）：
/// - EMA α=2/(N+1)，种子=round2(首收盘)；**链上传递 round2 后的前值**（存储即状态）
/// - 本轮 DIF/DEA/柱 用本轮 **raw EMA** 参与计算后输出时才 round2
///   （L1472 `DIF = 快线EMA - 慢线EMA` 在 round 之前；DEA 递推同样用 raw DIF）
/// - 柱 = DIF − DEA（L1481，×2 被注释）
pub struct MacdOut {
    pub dif: Vec<f64>,
    pub dea: Vec<f64>,
    pub hist: Vec<f64>,
}

fn round2(x: f64) -> f64 {
    // Python round(x, 2) 为 banker's rounding（ties-to-even）
    (x * 100.0).round_ties_even() / 100.0
}

pub fn macd(closes: &[f64], fast: usize, slow: usize, signal: usize) -> MacdOut {
    let af = 2.0 / (fast as f64 + 1.0);
    let as_ = 2.0 / (slow as f64 + 1.0);
    let ag = 2.0 / (signal as f64 + 1.0);
    let kf = (fast as f64 - 1.0) / (fast as f64 + 1.0);
    let ks = (slow as f64 - 1.0) / (slow as f64 + 1.0);
    let kg = (signal as f64 - 1.0) / (signal as f64 + 1.0);
    let n = closes.len();
    let mut dif = zeroed(n);
    let mut dea = zeroed(n);
    let mut hist = zeroed(n);
    if n == 0 {
        return MacdOut { dif, dea, hist };
    }
    // 链状态 = round2 后的存储值（与 Python 对象字段一致）
    let mut ef = round2(closes[0]);
    let mut es = round2(closes[0]);
    let mut de = 0.0f64; // DEA_EMA 种子 = DIF(首) = 0
    for i in 0..n {
        let (ef_raw, es_raw) = if i == 0 {
            (ef, es)
        } else {
            (
                closes[i] * af + ef * kf, // 递推读 round 后前值；本轮 raw
                closes[i] * as_ + es * ks,
            )
        };
        let d_raw = ef_raw - es_raw; // L1472：raw 相减
        let de_raw = if i == 0 { 0.0 } else { d_raw * ag + de * kg }; // DEA 本轮 raw 值
        dif[i] = round2(d_raw);
        dea[i] = round2(de_raw); // 存储输出与下一轮递推同值（L1478 计算用 raw，存储 round）
        hist[i] = round2(d_raw - de_raw); // L1481：raw − raw，之后才 round
        de = dea[i]; // 下一轮递推读 round 后存储值
        ef = round2(ef_raw);
        es = round2(es_raw);
    }
    MacdOut { dif, dea, hist }
}

/// 区间 MACD 柱面积（chan.py L3112 `K线.获取MACD`）
/// mode_total=true → "总"（阳+|阴|）；false → 按方向取"阳"(up)/"阴"(down)
pub fn macd_area(hist: &[f64], a: usize, b: usize, up_dir: bool, mode_total: bool) -> f64 {
    // 越界硬化：b 超出 hist 或 a > b 时按截断/空区间处理，不 panic
    let end = b.min(hist.len().saturating_sub(1));
    let (mut yang, mut yin) = (0.0, 0.0);
    if a <= end {
        for &v in &hist[a..=end] {
            if v >= 0.0 {
                yang += v;
            } else {
                yin += v;
            }
        }
    }
    if mode_total {
        yang + yin.abs()
    } else if up_dir {
        yang
    } else {
        yin
    }
}

/// 买卖点（chan.py 观察者.识别买卖点 为占位 L7296；按标准缠论规则实现，
/// 规则见本地 docs/semantics.md §7）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mmd {
    Buy1,
    Sell1,
    Buy2,
    Sell2,
    Buy3,
    Sell3,
    PzBeichi,
}

#[derive(Clone, Debug)]
pub struct MmdMark {
    /// 出现的原始 bar 序号
    pub bar: usize,
    pub kind: Mmd,
}

/// 中枢进入段：start_li 的前一线
fn p_enter(p: &Pivot) -> Option<usize> {
    if p.start_li == 0 {
        None
    } else {
        Some(p.start_li - 1)
    }
}

/// 中枢离开段：优先第三买卖线，否则末线后第一笔
fn p_leave(lines: &[Line], p: &Pivot) -> Option<usize> {
    if let Some(t) = p.tbs {
        return Some(t);
    }
    if p.end_li + 1 < lines.len() {
        Some(p.end_li + 1)
    } else {
        None
    }
}

pub fn detect_mmds(lines: &[Line], bi_pivots: &[Pivot], hist: &[f64]) -> Vec<MmdMark> {
    let mut out: Vec<MmdMark> = Vec::new();
    // ---- 三买/三卖 ----
    //
    // 【v2 修改】旧实现只检查中枢后第 1 笔（循环里 `else { break }`，实际只判 end_li+1），
    // 而结构上第 1 笔通常是「离开笔」、三买要判的是「回抽笔」→ 信号几乎不出（选股形同虚设）。
    // 现对齐 chan2zen/rust-chan 的口径（market.rs `signals()` 在 `pole.index == pivot.end()`
    // 后同时检查 poles[idx+1] 与 poles[idx+2]，`signal3_by` 只判「极点是否回到中枢」）：
    //   三买 = 中枢后 1~2 笔内出现「向下笔（回抽）最低点 > ZG」
    //   三卖 = 中枢后 1~2 笔内出现「向上笔（反抽）最高点 < ZD」
    // 中间若遇到离开笔（向上离开=武端 > ZG / 向下离开=武端 < ZD）则继续看下一笔；
    // 若该笔既未离开也未构成回抽 → 走势仍在中枢内，直接终止（与 rust-chan 一致）。
    for p in bi_pivots {
        if p.end_li + 1 >= lines.len() {
            continue;
        }
        let stop = (p.end_li + 2).min(lines.len() - 1);
        let mut j = p.end_li + 1;
        while j <= stop {
            let l = &lines[j];
            // 回抽笔不回中枢 → 三买；反抽笔不回中枢 → 三卖
            if !l.dir_up && l.low > p.zg {
                out.push(MmdMark {
                    bar: l.wu,
                    kind: Mmd::Buy3,
                });
                break;
            }
            if l.dir_up && l.high < p.zd {
                out.push(MmdMark {
                    bar: l.wu,
                    kind: Mmd::Sell3,
                });
                break;
            }
            // 离开笔：向上离开 = 武端（顶）高于 ZG；向下离开 = 武端（底）低于 ZD
            let left = (l.dir_up && l.wu_feat > p.zg) || (!l.dir_up && l.wu_feat < p.zd);
            if !left {
                break;
            }
            j += 1;
        }
    }
    // ---- 一买/一卖：趋势（相邻两中枢同向且区间不重叠）+ 离开段 MACD 面积背驰 ----
    // 记下离开段的线下标，二买/二卖直接按下标取，不必再按 bar 线性查找
    let mut one: Vec<(usize, bool)> = Vec::new(); // (离开段线下标, 是否一卖)
    for w in bi_pivots.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        let down_trend = b.zg < a.zd; // 下方中枢 → 向下趋势
        let up_trend = b.zd > a.zg; // 上方中枢 → 向上趋势
        if !down_trend && !up_trend {
            continue;
        }
        if let (Some(e), Some(v)) = (p_enter(b), p_leave(lines, b)) {
            let dir_up = lines[v].dir_up;
            let (ae, vl) = (
                macd_area(hist, lines[e].wen, lines[e].wu, dir_up, false),
                macd_area(hist, lines[v].wen, lines[v].wu, dir_up, false),
            );
            if down_trend && !dir_up {
                // 创新低 + 面积收缩 → 一买
                if lines[v].low < lines[b.start_li].low && ae != 0.0 && vl.abs() < ae.abs() {
                    out.push(MmdMark {
                        bar: lines[v].wu,
                        kind: Mmd::Buy1,
                    });
                    one.push((v, false));
                }
            }
            // 创新高 + 面积收缩 → 一卖
            if up_trend
                && dir_up
                && lines[v].high > lines[b.start_li].high
                && ae != 0.0
                && vl.abs() < ae.abs()
            {
                out.push(MmdMark {
                    bar: lines[v].wu,
                    kind: Mmd::Sell1,
                });
                one.push((v, true));
            }
        }
    }
    // ---- 二买/二卖：一买/一卖（向下/向上笔终点）后次级回调不破极值 ----
    for &(bi_idx, is_sell) in &one {
        if bi_idx + 2 < lines.len() {
            let d = &lines[bi_idx + 2];
            if !is_sell && !d.dir_up && d.low > lines[bi_idx].low {
                out.push(MmdMark {
                    bar: d.wu,
                    kind: Mmd::Buy2,
                });
            }
            if is_sell && d.dir_up && d.high < lines[bi_idx].high {
                out.push(MmdMark {
                    bar: d.wu,
                    kind: Mmd::Sell2,
                });
            }
        }
    }
    // ---- 盘整背驰标记：中枢进入段 vs 离开段（创极值时）----
    for p in bi_pivots {
        if let (Some(e), Some(v)) = (p_enter(p), p_leave(lines, p)) {
            let dir_up = lines[v].dir_up;
            let ae = macd_area(hist, lines[e].wen, lines[e].wu, dir_up, false);
            let vl = macd_area(hist, lines[v].wen, lines[v].wu, dir_up, false);
            let new_ext = if dir_up {
                lines[v].high > lines[p.start_li].high
            } else {
                lines[v].low < lines[p.start_li].low
            };
            if new_ext && ae != 0.0 && vl.abs() < ae.abs() {
                out.push(MmdMark {
                    bar: lines[v].wu,
                    kind: Mmd::PzBeichi,
                });
            }
        }
    }
    // 同一 bar 可能被多个中枢重复判定出同类买卖点（中枢重叠时），去重后再输出
    out.sort_by_key(|m| m.bar);
    out.dedup_by(|a, b| a.bar == b.bar && a.kind == b.kind);
    out
}
