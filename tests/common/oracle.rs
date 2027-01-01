//! 整数合成行情 + chan.py 笔端点 oracle 夹具（tests/fixtures/oracle_strokes.json）的公共部分。
//!
//! 行情发生器 [`oracle_ticks`] 与 tools/gen_oracle_fixture.py **逐位一致**（纯整数运算，
//! 价格单位 1 tick = 0.01）：夹具只存 chan.py 的笔端点，行情由这里复现；
//! 夹具里的 checksum 用来发现两端漂移。

use chanlun_tdx::chan::{build_strokes, merge_and_mark, Bar, Kind};
use serde_json::Value;

/// 64 位 LCG（与 gen_oracle_fixture.py 同参数）
pub struct Lcg(pub u64);

impl Lcg {
    /// 返回 [0, m)
    pub fn rnd(&mut self, m: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % m
    }
}

/// 整数合成行情 [open, high, low, close]（tick）：64 位 LCG，分段切换
/// 0 平台(低波动，大量包含) / 1 趋势 / 2 均值回归 / 3 高波动 四种形态；
/// 影线 0..3 制造大量同高/同低（并列极值），约 1/200 的 bar 跳空开盘。
/// 随机数的调用顺序也是发生器的一部分，改动必须与 Python 端同步。
pub fn oracle_ticks(seed: u64, n: usize) -> Vec<[i64; 4]> {
    let mut g = Lcg(seed);
    let (mut price, center) = (10000i64, 10000i64);
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let plen = 12 + g.rnd(40);
        let mode = g.rnd(4);
        let vol = [1i64, 3, 2, 12][mode as usize];
        let pull = [8i64, 0, 4, 0][mode as usize];
        let drift = if mode == 1 {
            g.rnd(2 * vol as u64 + 1) as i64 - vol
        } else {
            0
        };
        for _ in 0..plen {
            if out.len() >= n {
                break;
            }
            let gapv = center - price;
            let d = if pull != 0 && gapv != 0 {
                gapv.abs() / pull * gapv.signum()
            } else {
                0
            };
            let delta = d + g.rnd(2 * vol as u64 + 1) as i64 - vol + drift;
            let mut o = price;
            let mut c = o + delta;
            if c < 1000 {
                c = 2000 - c; // 反射，保证价格为正
            }
            if g.rnd(200) == 0 {
                // 偶发跳空：开盘偏离昨收
                o = c + g.rnd(41) as i64 - 20;
                if o < 1000 {
                    o = 2000 - o;
                }
            }
            let h = o.max(c) + g.rnd(4) as i64;
            let l = o.min(c) - g.rnd(4) as i64;
            out.push([o, h, l, c]);
            price = c;
        }
    }
    out
}

/// 行情校验和（64 位回绕），与夹具 `checksum` 比对以发现两端发生器漂移
pub fn checksum(ticks: &[[i64; 4]]) -> u64 {
    ticks.iter().fold(0u64, |s, b| {
        s.wrapping_add((b[0] as u64).wrapping_mul(31))
            .wrapping_add(b[1] as u64)
            .wrapping_add((b[2] as u64).wrapping_mul(3))
            .wrapping_add((b[3] as u64).wrapping_mul(7))
    })
}

pub fn ticks_to_bars(ticks: &[[i64; 4]]) -> Vec<Bar> {
    ticks
        .iter()
        .enumerate()
        .map(|(i, t)| Bar {
            ts: i as i64,
            open: t[0] as f64 / 100.0,
            high: t[1] as f64 / 100.0,
            low: t[2] as f64 / 100.0,
            close: t[3] as f64 / 100.0,
        })
        .collect()
}

/// 单个夹具用例的比对结果
pub struct CaseResult {
    pub name: String,
    pub ok: bool,
    /// 首个不一致处的说明
    pub detail: String,
    /// chan.py 的笔数
    pub bis: usize,
}

/// 跑一遍 `merge_and_mark` + `build_strokes`，与夹具里的 chan.py 输出逐项比对
/// （缠K数、顶/底标记数、笔端点的 bar/方向/特征值——特征值是输入价格的 min/max，
/// 两端都由 tick/100.0 得到，要求精确相等）。
pub fn check_case(v: &Value) -> CaseResult {
    let name = v["name"].as_str().unwrap_or("?").to_string();
    let fail = |detail: String| CaseResult {
        name: name.clone(),
        ok: false,
        detail,
        bis: v["bis"].as_array().map_or(0, |a| a.len()),
    };
    let ticks: Vec<[i64; 4]> = match (v["seed"].as_u64(), v["n"].as_u64()) {
        (Some(seed), Some(n)) => oracle_ticks(seed, n as usize),
        _ => v["bars"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                [
                    b[0].as_i64().unwrap(),
                    b[1].as_i64().unwrap(),
                    b[2].as_i64().unwrap(),
                    b[3].as_i64().unwrap(),
                ]
            })
            .collect(),
    };
    let want_sum = v["checksum"].as_u64().unwrap();
    if checksum(&ticks) != want_sum {
        return fail(format!(
            "行情发生器与夹具不一致: checksum rust={} py={want_sum}",
            checksum(&ticks)
        ));
    }
    let bars = ticks_to_bars(&ticks);
    let ks = merge_and_mark(&bars);
    if ks.len() != v["chank"].as_u64().unwrap() as usize {
        return fail(format!(
            "缠K数 rust={} py={}",
            ks.len(),
            v["chank"].as_u64().unwrap()
        ));
    }
    let fx = ks
        .iter()
        .filter(|k| matches!(k.kind, Some(Kind::Top) | Some(Kind::Bottom)))
        .count();
    if fx != v["fractals"].as_u64().unwrap() as usize {
        return fail(format!(
            "顶/底标记数 rust={fx} py={}",
            v["fractals"].as_u64().unwrap()
        ));
    }
    let eps = build_strokes(&bars, &ks);
    let actual: Vec<(usize, usize, i64, f64, f64)> = eps
        .windows(2)
        .map(|w| {
            (
                ks[w[0].k].mark_bar,
                ks[w[1].k].mark_bar,
                if w[1].top { 1 } else { -1 },
                w[0].feat,
                w[1].feat,
            )
        })
        .collect();
    let expect: Vec<(usize, usize, i64, f64, f64)> = v["bis"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e[0].as_u64().unwrap() as usize,
                e[1].as_u64().unwrap() as usize,
                e[2].as_i64().unwrap(),
                e[3].as_i64().unwrap() as f64 / 100.0,
                e[4].as_i64().unwrap() as f64 / 100.0,
            )
        })
        .collect();
    if actual.len() != expect.len() {
        return fail(format!(
            "笔数 rust={} py={}；rust 尾笔={:?} py 尾笔={:?}",
            actual.len(),
            expect.len(),
            actual.last(),
            expect.last()
        ));
    }
    for (i, (a, e)) in actual.iter().zip(&expect).enumerate() {
        if a != e {
            return fail(format!(
                "笔 {i}: rust=({}, {}, {}, {:.2}, {:.2}) py=({}, {}, {}, {:.2}, {:.2})",
                a.0, a.1, a.2, a.3, a.4, e.0, e.1, e.2, e.3, e.4
            ));
        }
    }
    CaseResult {
        name,
        ok: true,
        detail: String::new(),
        bis: expect.len(),
    }
}
