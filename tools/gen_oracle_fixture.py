# -*- coding: utf-8 -*-
"""gen_oracle_fixture.py — 运行 YuYuKunKun/chanlun.py 参考实现，导出「大样本笔端点」oracle 夹具。

tests/fixtures/parity_*.json 只有 600~800 根K线，区分不出流式 `笔.分析` 的细微差异
（旧的近似实现在那三份夹具上全对，却在 2 万根随机序列上 0/15 一致）。本工具用**整数行情
发生器**生成 2 万根级序列，只导出 chan.py 的笔端点（bis），行情本身不入库——
tests/oracle.rs 用同一发生器逐位复现后再比对。

用法（仓库根目录；chan.py 目录按路径传入，不要在其目录下运行解释器）:
    python -I tools/gen_oracle_fixture.py <chan.py 所在目录> [--jobs 3]
        [--large 6] [--medium 8] [--small 6] [--out tests/fixtures/oracle_strokes.json]

依赖：chan.py 顶层 import 的 loguru / requests（backtrader、parse 缺失时自动注入桩，
笔分析路径不会调用它们）。

行情发生器 oracle_ticks 与 tests/common/oracle.rs 逐位一致（纯整数运算，价格单位 0.01），
改动必须两端同步；夹具里的 checksum 用来发现两端漂移。

输出 tests/fixtures/oracle_strokes.json:
    cases[].seed / n : 整数行情参数（Rust 端用同一发生器复现）
    cases[].bars     : 手写小序列 [[open, high, low, close], ...]（tick 整数）
    cases[].checksum : 行情校验和（64 位回绕）
    cases[].chank    : 终态缠K数
    cases[].fractals : 终态顶/底标记数
    cases[].bis      : [[文bar, 武bar, 方向(1上/-1下), 文值tick, 武值tick], ...]
"""
import argparse
import json
import site
import sys
import types
from datetime import datetime, timedelta
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PERIOD = 86400
START = datetime(2024, 1, 1)
MASK = (1 << 64) - 1
# 与 tests/common/oracle.rs 同名常量一致
LCG_MUL = 6364136223846793005
LCG_ADD = 1442695040888963407


def oracle_ticks(seed: int, n: int) -> list:
    """整数合成行情（tick，1 tick = 0.01）：64 位 LCG，分段切换
    0 平台(低波动，大量包含) / 1 趋势 / 2 均值回归 / 3 高波动 四种形态；
    影线 0..3 制造大量同高/同低（并列极值），约 1/200 的 bar 跳空开盘。"""
    st = seed & MASK

    def rnd(m: int) -> int:
        nonlocal st
        st = (st * LCG_MUL + LCG_ADD) & MASK
        return (st >> 33) % m

    price = center = 10000
    out = []
    while len(out) < n:
        plen = 12 + rnd(40)
        mode = rnd(4)
        vol = (1, 3, 2, 12)[mode]
        pull = (8, 0, 4, 0)[mode]
        drift = rnd(2 * vol + 1) - vol if mode == 1 else 0
        for _ in range(plen):
            if len(out) >= n:
                break
            gapv = center - price
            d = (abs(gapv) // pull) * (1 if gapv > 0 else -1) if pull and gapv else 0
            delta = d + rnd(2 * vol + 1) - vol + drift
            o = price
            c = o + delta
            if c < 1000:  # 反射，保证价格为正
                c = 2000 - c
            if rnd(200) == 0:  # 偶发跳空：开盘偏离昨收
                o = c + rnd(41) - 20
                if o < 1000:
                    o = 2000 - o
            h = max(o, c) + rnd(4)
            l = min(o, c) - rnd(4)
            out.append((o, h, l, c))
            price = c
    return out


def checksum(ticks: list) -> int:
    s = 0
    for o, h, l, c in ticks:
        s = (s + o * 31 + h + l * 3 + c * 7) & MASK
    return s


def edge_series() -> dict:
    """手写边界序列（tick）：单调 / 全平 / 短锯齿 / 同高双顶 / 密集包含 / 跳空 / 极短输入。"""
    out = {}
    out["flat"] = [(100, 100, 100, 100)] * 80
    out["mono_up"] = [(100 + i, 101 + i, 100 + i, 101 + i) for i in range(80)]
    out["mono_down"] = [(200 - i, 200 - i, 199 - i, 199 - i) for i in range(80)]
    zig = []
    p = 100
    for blk in range(24):  # 每 5 根单向走 1 tick，10 根一个顶/底
        for _ in range(5):
            q = p + (1 if blk % 2 == 0 else -1)
            zig.append((p, max(p, q), min(p, q), q))
            p = q
    out["zigzag5"] = zig
    same = []  # 两次冲到同一高点 120 再回落：双顶同高
    for rnd_ in range(4):
        for p in range(100, 120, 2):
            same.append((p, p + 2, p, p + 2))
        for p in range(120, 100, -2):
            same.append((p, p, p - 2, p - 2))
    out["same_high"] = same
    out["contain_heavy"] = [(100, 100 + i % 3, 100 - i % 4, 100) for i in range(120)]
    gap = []
    for i, (o, h, l, c) in enumerate(oracle_ticks(5, 200)):
        if i % 7 == 0:  # 每 7 根一根跳空开盘
            o = c + (i % 3 - 1) * 5
            h, l = max(o, c) + 1, min(o, c) - 1
        gap.append((o, h, l, c))
    out["gap7"] = gap
    out["tiny1"] = [(100, 101, 99, 100)]
    out["tiny2"] = [(100, 101, 99, 100), (101, 103, 100, 102)]
    out["tiny3_top"] = [(100, 101, 99, 100), (101, 103, 100, 102), (102, 103, 100, 101)]
    return out


def install_stubs() -> None:
    """chan.py 顶层 `from parse import parse` / `import backtrader as bt`：
    只在交易/抓取路径用到，笔分析不会调用；缺失时注入最小桩。"""
    try:
        import parse  # noqa: F401
    except ImportError:
        m = types.ModuleType("parse")
        m.parse = lambda *a, **k: (_ for _ in ()).throw(NotImplementedError("stub"))
        sys.modules["parse"] = m
    try:
        import backtrader  # noqa: F401
    except ImportError:
        bt = types.ModuleType("backtrader")

        class _Base:
            pass

        class Strategy(_Base):
            pass

        class feeds:
            class DataBase(_Base):
                pass

        class Order:
            Limit = "Limit"
            Stop = "Stop"

        bt.Strategy = Strategy
        bt.feeds = feeds
        bt.Order = Order
        bt.date2num = lambda *a, **k: (_ for _ in ()).throw(NotImplementedError("stub"))
        sys.modules["backtrader"] = bt


_YUYU = None


def load_chan(chan_dir: str):
    global _YUYU
    if _YUYU is None:
        try:
            import loguru  # noqa: F401
        except ImportError:
            # pip install --user 装的包在用户 site；-I 隔离模式下不在路径里，显式加回
            site.addsitedir(site.getusersitepackages())
        install_stubs()
        sys.path[:0] = [chan_dir]
        sys.setrecursionlimit(200000)
        import chan as yuyu  # noqa: E402

        from loguru import logger

        logger.remove()
        _YUYU = yuyu
    return _YUYU


def run_case(args) -> dict:
    chan_dir, name, ticks = args
    yuyu = load_chan(chan_dir)
    obs = yuyu.观察者(name, PERIOD, yuyu.缠论配置())
    for i, (o, h, l, c) in enumerate(ticks):
        obs.投喂原始数据(START + timedelta(seconds=i * PERIOD), o / 100, h / 100, l / 100, c / 100, 1000.0)
    bis = [
        [
            b.文.中.标的K线.序号,
            b.武.中.标的K线.序号,
            1 if b.方向 == yuyu.相对方向.向上 else -1,
            round(b.文.分型特征值 * 100),
            round(b.武.分型特征值 * 100),
        ]
        for b in obs.笔序列
    ]
    fractals = sum(1 for k in obs.缠论K线序列 if k.分型 in (yuyu.分型结构.顶, yuyu.分型结构.底))
    return name, {"chank": len(obs.缠论K线序列), "fractals": fractals, "bis": bis}


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("chan_dir", help="chan.py 所在目录")
    ap.add_argument("--jobs", type=int, default=3, help="并行进程数（每个进程一份完整序列，约 0.5GB）")
    ap.add_argument("--large", type=int, default=6, help="2 万根序列的个数（seed = 101 的倍数）")
    ap.add_argument("--medium", type=int, default=8, help="3000 根序列的个数")
    ap.add_argument("--small", type=int, default=6, help="300 根序列的个数")
    ap.add_argument("--out", default=str(ROOT / "tests" / "fixtures" / "oracle_strokes.json"))
    a = ap.parse_args()

    plan = []
    for k in range(1, a.large + 1):
        plan.append((f"large_s{101 * k}", {"seed": 101 * k, "n": 20000}))
    # 回归样本：旧实现（「跳右」写成 jump(f.k+2)）在这个种子上撞 200 万次迭代上限，
    # 2 万根只剩 106 笔（chan.py 为 638 笔），单次耗时 1 秒以上
    plan.append(("large_s1960479911", {"seed": 1960479911, "n": 20000}))
    for s in range(1, a.medium + 1):
        plan.append((f"medium_s{s}", {"seed": s, "n": 3000}))
    for s in range(1, a.small + 1):
        plan.append((f"small_s{s}", {"seed": s, "n": 300}))
    for name, bars in edge_series().items():
        plan.append((name, {"bars": [list(b) for b in bars]}))

    jobs = []
    for name, spec in plan:
        ticks = oracle_ticks(spec["seed"], spec["n"]) if "seed" in spec else [tuple(b) for b in spec["bars"]]
        jobs.append((name, ticks))
    # 大序列先排：并行时长尾最短
    jobs.sort(key=lambda j: -len(j[1]))
    if a.jobs > 1:
        import multiprocessing

        with multiprocessing.get_context("fork").Pool(a.jobs) as pool:
            results = dict(
                pool.map(run_case, [(a.chan_dir, name, ticks) for name, ticks in jobs])
            )
    else:
        results = {name: run_case((a.chan_dir, name, ticks)) for name, ticks in jobs}

    cases = []
    for name, ticks in sorted(jobs, key=lambda j: [n for n, _ in plan].index(j[0])):
        r = results[name]
        spec = dict(plan)[name]
        cases.append({**spec, "name": name, "checksum": checksum(ticks), **r})
        print(f"{name}: bars={len(ticks)} chank={r['chank']} fx={r['fractals']} bis={len(r['bis'])}", flush=True)
    doc = {
        "generator": "oracle_ticks v1 — tools/gen_oracle_fixture.py 与 tests/common/oracle.rs 逐位一致",
        "reference": "YuYuKunKun/chanlun.py 主干（2026-12 版，笔.分析 L5071），默认配置",
        "price_unit": "tick = 0.01；bis 的文值/武值为 tick 整数",
        "cases": cases,
    }
    Path(a.out).write_text(json.dumps(doc, ensure_ascii=False, separators=(",", ":")), encoding="utf-8")
    print(f"wrote {a.out}: {len(cases)} cases")


if __name__ == "__main__":
    main()
