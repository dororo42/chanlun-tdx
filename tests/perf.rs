//! 大序列性能护栏（release 模式、默认忽略）：
//!
//! ```text
//! cargo test --release --test perf -- --ignored
//! ```
//!
//! 通达信分钟级图表可加载 10 万根以上 K 线，且每次行情刷新都会重算。这里对最坏路径
//! 设宽松的绝对上限（本机实测值的 30 倍以上，留足共享 CI runner 的波动空间），
//! 防止平方复杂度的扫描再次混进来——那种回退在日线（几千根）上察觉不到，
//! 在分钟线上就是每次刷新卡顿几百毫秒到数秒。

use chanlun_tdx::chan::*;
use std::time::{Duration, Instant};

type CalcFunc = unsafe extern "C" fn(i32, *mut f32, *const f32, *const f32, *const f32);

/// 均值回归的正价格合成行情（围绕 25 波动，不会漂成负数而被入口层剔除）
fn synth(n: usize) -> Vec<Bar> {
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rand01 = move || {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((s >> 33) as f64) / ((1u64 << 31) as f64)
    };
    let mut v = Vec::with_capacity(n);
    let mut price = 25.0f64;
    for i in 0..n {
        price += (i as f64 * 0.06).sin() * 0.35 + (rand01() - 0.5) * 0.8 + 0.03 * (25.0 - price);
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

/// 取多次中的最快值，排除调度/降频噪声
fn fastest<T>(runs: usize, mut f: impl FnMut() -> T) -> Duration {
    let mut best = Duration::MAX;
    for _ in 0..runs {
        let t = Instant::now();
        std::hint::black_box(f());
        best = best.min(t.elapsed());
    }
    best
}

/// `build_strokes`（chan.py 流式 `笔.分析` 的事件回放）10 万根必须保持近线性。
/// 本机 release 实测约 30ms（分析任务约 2.1 个/根）；回放「修复错过的笔」时若扫到终态
/// 序列末尾而不是此刻的末根缠K，会退化成每根K线 O(n) 的空转，实测 600ms+。
#[test]
#[ignore]
fn build_strokes_stays_near_linear_at_100k() {
    let bars = synth(100_000);
    let ks = merge_and_mark(&bars);
    assert!(
        ks.len() > 50_000,
        "样本缠K数不足，护栏失去意义: {}",
        ks.len()
    );
    let d = fastest(5, || build_strokes(&bars, &ks));
    eprintln!("build_strokes 10 万根: {d:?}");
    assert!(
        d < Duration::from_millis(300),
        "build_strokes 处理 10 万根耗时 {d:?}（上限 300ms）——疑似回到平方复杂度的扫描"
    );
    // 分析任务数护栏：实测约 2.1 个/根，8/根 仍远低于 build_strokes 的上限（256/根）。
    // 超过 8/根 说明回放走进了对 chan.py 自身也会 RecursionError 的病态路径。
    assert!(
        build_strokes_with_limit(&bars, &ks, bars.len() * 8).is_some(),
        "build_strokes 10 万根的分析任务数超过 8 个/根"
    );
}

/// 经 FFI 入口的整条管线（与通达信调用方式一致）：10 万根下一次重算。
/// 本机 release 实测约 80ms（含入口清洗、20 路输出分配、笔的事件回放）。
#[test]
#[ignore]
fn ffi_full_recompute_at_100k_under_budget() {
    let bars = synth(100_000);
    let hi: Vec<f32> = bars.iter().map(|b| b.high as f32).collect();
    let lo: Vec<f32> = bars.iter().map(|b| b.low as f32).collect();
    let mut cl: Vec<f32> = bars.iter().map(|b| b.close as f32).collect();
    let f: CalcFunc = chanlun_tdx::calc_bi_mark;
    let mut out = vec![0f32; bars.len()];
    let mut run = |cl: &[f32]| unsafe {
        f(
            bars.len() as i32,
            out.as_mut_ptr(),
            hi.as_ptr(),
            lo.as_ptr(),
            cl.as_ptr(),
        );
        std::hint::black_box(&out);
    };
    let mut misses = Vec::new();
    for _ in 0..3 {
        // 每轮改一个收盘价 → 必然 cache miss
        cl[7] += 0.25;
        misses.push(fastest(1, || run(&cl)));
    }
    let worst = misses.into_iter().max().unwrap();
    eprintln!("FFI 入口 10 万根全量重算: {worst:?}");
    assert!(
        worst < Duration::from_millis(1000),
        "FFI 入口 10 万根全量重算耗时 {worst:?}（上限 1000ms）"
    );
}
