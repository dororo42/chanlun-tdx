#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""对编译产物 DLL 做冒烟验证——按通达信的方式加载并调用，而不是只测 rlib。

用法：
    python tools/smoke_dll.py <chanlun_tdx.dll> [--arch x86|x64]   # 依赖 + 协议 + 计算 + 并发
    python tools/smoke_dll.py <chanlun_tdx.dll> --pe-only           # 只读 PE（给非本机位数的 DLL 用）

cargo test 跑的是 rlib；通达信实际加载的是 DLL，此前几次崩溃（结构体布局、缺运行库）
都只有加载真 DLL 才能暴露。检查项：
  1. 依赖  ：导入表不得出现 VC++ 运行库（VCRUNTIME140/MSVCP140 等）——用户机器没装
              VC++ Redistributable 时通达信会加载失败（32 位通达信更常见）；
  2. 导出  ：RegisterTdxFunc 必须导出；PE 是 DLL、目标位数与构建矩阵一致（--arch）；
  3. 协议  ：RegisterTdxFunc 回写函数表地址；按 C 端 packed 布局逐项读表，
              mark 1..20 连续、函数指针非空、以 mark=0 结尾（与通达信读表方式一致）；
  4. 计算  ：20 路 mark 在 正常 / 全非法 / 零长度 / 空指针 / 负长度 输入下不崩；
              输出缓冲区先预填 NaN，调用后不得残留（整行重写，不是只写一半）；
  5. 缓存  ：同一长度的不同行情、只差 1 个 float32 的行情、整体 ×2 的行情、超出槽位数的
              6 组行情交替调用，每组结果都与首次计算一致；非法行情夹在中间时不得拿到有效
              行情的缓存；行情整体 ×2 时价格类输出 ×2、标记类输出不变（独立于缓存的判据）；
  6. 空洞  ：含非法 bar 的序列，有效位置的输出 == 去掉该 bar 的输出；
  7. 并发  ：多线程交替调用，结果与单线程逐位一致。

只读 PE 的路径（32 位 DLL + 64 位 Python）覆盖不到 3~7 项，这些由 CI 的
`cargo test --release --target i686-pc-windows-msvc` 在 rlib 层面补测。
"""
import argparse
import array
import ctypes
import math
import random
import re
import struct
import sys
import threading
from pathlib import Path

# Windows 控制台默认 cp1252/cp936，中文输出会 UnicodeEncodeError；统一强制 UTF-8
if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8")

MARK_COUNT = 20
RANGE_MARKS = {5, 6, 10, 18}  # 中枢上下沿：非法 bar 的位置沿用前值，其余 mark 置 0
# 随 VC++ Redistributable 分发的运行库。注意系统自带的 msvcrt.dll 不算（所有 Windows 都有），
# 所以 msvcr 后面必须跟版本数字（msvcr100/120/140…）。
VC_RUNTIME = re.compile(r"^(vcruntime|msvcp|msvcr\d|ucrtbase|concrt|vccorlib).*\.dll$", re.I)
# IMAGE_FILE_HEADER.Machine
MACHINES = {0x14C: "x86", 0x8664: "x64", 0xAA64: "arm64"}
IMAGE_FILE_DLL = 0x2000
NAN = float("nan")

FAIL = []


def check(ok, msg):
    print(f"  [{'OK' if ok else 'FAIL'}] {msg}")
    if not ok:
        FAIL.append(msg)


# ---------------------------------------------------------------- PE 解析

def pe_info(path):
    """返回 PE 概要字典（导入的 DLL 名、导出的函数名、目标位数、是否 DLL）。只依赖标准库。"""
    b = Path(path).read_bytes()
    pe = struct.unpack_from("<I", b, 0x3C)[0]
    if b[pe : pe + 4] != b"PE\0\0":
        raise ValueError(f"{path} 不是 PE 文件")
    machine = struct.unpack_from("<H", b, pe + 4)[0]
    nsec = struct.unpack_from("<H", b, pe + 6)[0]
    optsz = struct.unpack_from("<H", b, pe + 20)[0]
    characteristics = struct.unpack_from("<H", b, pe + 22)[0]
    opt = pe + 24
    ddir = opt + (112 if struct.unpack_from("<H", b, opt)[0] == 0x20B else 96)
    sections = [
        struct.unpack_from("<IIII", b, opt + optsz + 40 * i + 8) for i in range(nsec)
    ]  # (虚拟大小, 虚拟地址, 原始大小, 原始偏移)

    def off(rva):
        for vsize, va, rsize, raw in sections:
            if va <= rva < va + max(vsize, rsize):
                return raw + rva - va
        raise ValueError(f"RVA {rva:#x} 不在任何节内")

    def cstr(rva):
        o = off(rva)
        return b[o : b.index(b"\0", o)].decode("ascii", "replace")

    def directory(index):
        rva, _ = struct.unpack_from("<II", b, ddir + 8 * index)
        return rva

    imports = []
    rva = directory(1)
    if rva:
        o = off(rva)
        while any(struct.unpack_from("<IIIII", b, o)):  # 全 0 = 导入表结束
            imports.append(cstr(struct.unpack_from("<I", b, o + 12)[0]))
            o += 20

    exports = []
    rva = directory(0)
    if rva:
        # IMAGE_EXPORT_DIRECTORY：NumberOfNames@24，AddressOfNames@32
        o = off(rva)
        nname = struct.unpack_from("<I", b, o + 24)[0]
        o = off(struct.unpack_from("<I", b, o + 32)[0])
        exports = [cstr(struct.unpack_from("<I", b, o + 4 * i)[0]) for i in range(nname)]
    return {
        "imports": imports,
        "exports": exports,
        "arch": MACHINES.get(machine, hex(machine)),
        "is_dll": bool(characteristics & IMAGE_FILE_DLL),
    }


# ---------------------------------------------------------------- 通达信调用协议

# extern "C" = __cdecl（32 位上不能用 WINFUNCTYPE，那是 __stdcall）
REGISTER = ctypes.CFUNCTYPE(ctypes.c_int32, ctypes.POINTER(ctypes.c_void_p))
FP = ctypes.POINTER(ctypes.c_float)
CALC = ctypes.CFUNCTYPE(None, ctypes.c_int32, FP, FP, FP, FP)


def read_table(p):
    """按 C 端 `#pragma pack(1) struct { WORD nFuncMark; pPluginFUNC pCallFunc; }` 的字节布局
    逐项读表，返回 {mark: 函数指针}，以 mark=0 结尾。不用 ctypes.Structure：带 `_pack_` 的
    结构体在 Python 3.14 起弃用（3.19 起报错）；而且 x64 上函数指针紧跟在 2 字节 mark
    之后，落在非 8 字节对齐的地址上。按字节拼最贴近通达信的读法，也不受 Python 版本影响。"""
    ptr = ctypes.sizeof(ctypes.c_void_p)
    raw = ctypes.cast(p, ctypes.POINTER(ctypes.c_ubyte))
    marks = {}
    for i in range(64):  # 通达信也是读到 mark=0 为止；上限防脏数据死循环
        base = i * (2 + ptr)
        mark = raw[base] | (raw[base + 1] << 8)
        if mark == 0:
            return marks
        addr = int.from_bytes(bytes(raw[base + 2 : base + 2 + ptr]), sys.byteorder)
        if not addr:
            raise RuntimeError(f"mark {mark} 的函数指针为空")
        marks[mark] = CALC(addr)
    raise RuntimeError("函数表没有以 mark=0 结尾")


def load_table(path):
    """加载 DLL → RegisterTdxFunc → 按通达信方式读表，返回 {mark: 函数指针}"""
    dll = ctypes.CDLL(str(Path(path).resolve()))
    register = REGISTER(("RegisterTdxFunc", dll))
    p = ctypes.c_void_p()
    if register(ctypes.byref(p)) != 1 or not p:
        raise RuntimeError("RegisterTdxFunc 未返回 1 或未回写函数表地址")
    marks = read_table(p)
    if sorted(marks) != list(range(1, MARK_COUNT + 1)):
        raise RuntimeError(f"函数表 mark 异常: {sorted(marks)}（期望 1..{MARK_COUNT}）")
    return dll, marks


def f32buf(values):
    """Python float 序列 → float32 缓冲区（与通达信传入的精度一致）"""
    a = array.array("f", values)
    return (ctypes.c_float * len(a)).from_buffer_copy(a.tobytes())


def call(calc, hi, lo, cl, out=None, n=None, fill=0.0):
    """调一次计算函数，返回输出（array，float32 精度）。

    调用前把输出缓冲区整段预填成 fill：通达信的输出缓冲区是复用的，DLL 必须 n 个位置
    全部重写。全零输出尤其要靠预填才能证明「写了 0」而不是「没写」——默认的零初始化
    缓冲区下，一个什么都不写就返回的 DLL 也能通过「输出全零」的比较。"""
    n = len(hi) if n is None else n
    out = (ctypes.c_float * max(n, 1))() if out is None else out
    for i in range(len(out)):
        out[i] = fill
    calc(n, out, hi, lo, cl)
    a = array.array("f")
    a.frombytes(bytes(out)[: 4 * max(n, 0)])
    return a


def next_f32(x):
    """正的 float32 抬高 1 ULP。不能直接用 math.nextafter：它走的是 double 步长，
    比 float32 的 ULP 小得多，转回 float32 会四舍五入回原值。"""
    (bits,) = struct.unpack("<I", array.array("f", [x]).tobytes())
    return struct.unpack("<f", struct.pack("<I", bits + 1))[0]


def synth(n, seed=20261212):
    """均值回归的正价格合成行情（不会漂成负数而被入口层当非法值剔除）"""
    rnd = random.Random(seed)
    price, hi, lo, cl = 25.0, [], [], []
    for i in range(n):
        price += math.sin(i * 0.06) * 0.35 + (rnd.random() - 0.5) * 0.8 + 0.03 * (25.0 - price)
        c = price + (rnd.random() - 0.5) * 0.6
        hi.append(max(price, c) + rnd.random() * 0.5)
        lo.append(min(price, c) - rnd.random() * 0.5)
        cl.append(c)
        price = c
    return hi, lo, cl


def all_marks(marks, hi, lo, cl, fill=0.0):
    return {m: call(f, hi, lo, cl, fill=fill).tolist() for m, f in marks.items()}


def no_nan(rows):
    return all(not math.isnan(v) for r in rows.values() for v in r)


# ---------------------------------------------------------------- 检查项

def check_pe(path, arch=None):
    print("=== 1) PE 依赖 / 导出 ===")
    info = pe_info(path)
    imports, exports = info["imports"], info["exports"]
    bad = [d for d in imports if VC_RUNTIME.match(d)]
    print(f"  架构 {info['arch']}，{len(exports)} 个导出；导入 ({len(imports)}): {', '.join(imports)}")
    check(info["is_dll"], "PE 文件头带 IMAGE_FILE_DLL 标志")
    if arch:
        got = info["arch"]
        check(got == arch, "目标位数与构建矩阵一致" if got == arch else f"目标位数不符：期望 {arch}，实为 {got}")
    check(not bad, f"不依赖 VC++ 运行库（发现: {bad}）" if bad else "不依赖 VC++ 运行库")
    check("RegisterTdxFunc" in exports, "导出 RegisterTdxFunc")


def check_runtime(path):
    print("=== 2) 加载 / 函数表 ===")
    dll, marks = load_table(path)  # noqa: F841 —— 持有引用，防止 DLL 被卸载
    check(True, f"加载并注册成功，mark 1..{MARK_COUNT} 函数指针非空")

    print("=== 3) 计算（正常 / 全非法 / 零长度 / 空指针 / 负长度）===")
    n = 800
    hi, lo, cl = (f32buf(x) for x in synth(n))
    rows = all_marks(marks, hi, lo, cl, fill=NAN)
    check(all(len(r) == n for r in rows.values()), "20 路输出长度 == DataLen")
    check(no_nan(rows), "输出整行重写（NaN 预填无残留）")
    check(
        all(math.isfinite(v) for r in rows.values() for v in r),
        "正常行情输出全部为有限值",
    )
    strokes = sum(1 for v in rows[3] if v != 0.0)
    check(strokes >= 10, f"正常行情识别出笔端点（{strokes} 个）")

    for label, bad in [("置 0", 0.0), ("NaN", float("nan")), ("Inf", float("inf"))]:
        z = f32buf([bad] * n)
        got = all_marks(marks, z, z, z, fill=NAN)
        # NaN != 0.0：预填的 NaN 一旦残留，这条比较就失败——全零是「写出来的 0」
        check(
            all(v == 0.0 for r in got.values() for v in r),
            f"全非法行情（{label}）输出全零、不崩",
        )

    # 长度 ≤ 0 / 空指针：原样返回，输出缓冲区一个位置都不许动（预填哨兵验证）
    guard = (ctypes.c_float * 64)()
    for i in range(64):
        guard[i] = 7.5
    want = [7.5] * 64
    marks[1](0, guard, hi, lo, cl)
    marks[1](-1, guard, hi, lo, cl)
    marks[1](-2147483648, guard, hi, lo, cl)  # i32 最小值：钳到 0 之前不得回绕
    marks[1](n, None, hi, lo, cl)
    marks[1](n, (ctypes.c_float * n)(), None, lo, cl)
    check(list(guard) == want, "DataLen<=0 / 空指针 安全返回、不写输出缓冲区")

    print("=== 4) 缓存（同长异内容 / 相邻浮点 / 槽位轮换 / 非法夹在中间 / 缩放不变）===")
    sets = {}  # 名称 → 输入三元组
    base = {"A": rows}
    sets["A"] = (hi, lo, cl)

    def add(name, vals):
        # 首次见到这组输入必然未命中：此时算出的结果作为该输入的基准
        h, l, c = (f32buf(x) for x in vals)
        sets[name] = (h, l, c)
        base[name] = all_marks(marks, h, l, c, fill=NAN)

    add("B", synth(n, seed=1))  # 与 A 同长度、结构不同
    # 与 A 只差 1 个 float32 的行情：命中路径与未命中路径写出的结果必须一致。
    # （缓存键是否逐位比较原始输入，黑盒层面查不出来，由 src/lib.rs 的单元测试负责）
    ulp = [list(x) for x in synth(n)]
    ulp[0][n // 2] = next_f32(ulp[0][n // 2])  # 最高价抬高 1 ULP，仍是合法 bar
    add("A'", ulp)
    # 自检：A' 必须真的只差这 1 个 float32，否则上面的比较是空转
    a2 = sets["A'"]
    diff = sum(x != y for x, y in zip(bytes(a2[0]), bytes(hi)))  # 最高价缓冲区的差异字节数
    check(0 < diff <= 4 and bytes(a2[1]) == bytes(lo) and bytes(a2[2]) == bytes(cl), "A' 与 A 只差 1 个 float32（用例自检）")
    # 6 组不同长度 > 缓存槽位数：轮流淘汰后再算，结果必须不变
    for k in range(1, 7):
        add(f"L{k}", [x[: n - k] for x in (hi, lo, cl)])

    # 独立判据：行情整体 ×2（长度不变）后，价格类输出必须逐位 ×2、标记类输出逐位不变。
    # 「与首次计算一致」的基准本身是经过缓存算出来的，查不出「A 拿到了 B 的输出」；
    # 缠论结构只由价格的相对关系决定，缩放不变性不依赖任何缓存状态（乘 2 在 IEEE 浮点下无舍入）。
    add("2A", [[v * 2.0 for v in x] for x in (hi, lo, cl)])
    viol = [
        m
        for m in marks
        if not (
            all(y == 2 * x for x, y in zip(base["A"][m], base["2A"][m]))
            or all(y == x for x, y in zip(base["A"][m], base["2A"][m]))
        )
    ]
    check(not viol, "行情整体 ×2：价格类输出 ×2、标记类输出不变" + (f"（不满足: mark {viol}）" if viol else ""))

    # 同长度、结构不同的两组行情，输出必须真的不同（至少一路不同）：只按长度（或只按会撞车的
    # 指纹）做键的缓存会让后一组拿到前一组的输出。对 2A 也一样——至少有一路随价格幅度变化。
    for name in ("B", "2A"):
        same = [m for m in marks if base[name][m] == base["A"][m]]
        check(len(same) < MARK_COUNT, f"{name} 与 A 同长度、内容不同 → 输出不同（{MARK_COUNT - len(same)} 路有差异）")

    check(no_nan(base), "首次计算（未命中路径）整行重写")
    order = ["L6", "2A", "L1", "A'", "B", "L4", "A", "L2", "L5", "B", "A", "A'", "L3"]
    stable = all(all_marks(marks, *sets[name]) == base[name] for name in order)
    check(stable, "交替调用 13 次，结果与首次计算逐位一致")

    # 有效行情 → 全非法 → 有效行情：非法行情不得拿到有效行情的缓存，反过来也不行
    z = f32buf([0.0] * n)
    zeros = {m: [0.0] * n for m in marks}
    ok = all(
        all_marks(marks, z, z, z, fill=NAN) == zeros and all_marks(marks, hi, lo, cl, fill=NAN) == base["A"]
        for _ in range(2)
    )
    check(ok, "非法行情与有效行情交替，各自结果正确")

    print("=== 5) 非法 bar 空洞不变量 ===")
    ok = True
    detail = ""
    for k in (0, 300, n - 1):
        for label, bad in [("0", 0.0), ("NaN", float("nan")), ("Inf", float("inf"))]:
            # 第 k 根替换成非法值（长度不变）；参考序列 = 直接去掉第 k 根
            h2, l2, c2 = (f32buf(x[:k] + [bad] + x[k + 1 :]) for x in (hi, lo, cl))
            hr, lr, cr = (f32buf(x[:k] + x[k + 1 :]) for x in (hi, lo, cl))
            for m, f in marks.items():
                got = call(f, h2, l2, c2).tolist()
                exp = call(f, hr, lr, cr).tolist()
                want = exp[k - 1] if (m in RANGE_MARKS and k > 0) else 0.0
                if not (
                    got[:k] == exp[:k] and got[k + 1 :] == exp[k:] and got[k] == want
                ):
                    ok = False
                    detail = detail or f"mark {m} k={k} bad={label}"
    check(ok, "非法 bar 的输出 == 去掉该 bar" + (f"（首个偏差: {detail}）" if detail else ""))

    print("=== 6) 并发隔离 ===")
    csets = [
        tuple(f32buf(x[:: 1 + s]) for x in (hi, lo, cl))  # 不同长度 → 不同数据
        for s in range(1, 6)
    ]
    expected = [all_marks(marks, *s) for s in csets]
    errors = []

    def worker(t):
        try:
            for rnd in range(25):
                s = (rnd * 2 + t) % len(csets)
                got = all_marks(marks, *csets[s])
                if got != expected[s]:
                    errors.append(f"线程 {t} 第 {rnd} 轮结果被串扰")
        except Exception as e:  # noqa: BLE001 —— 任何异常都算失败
            errors.append(f"线程 {t} 异常: {e}")

    threads = [threading.Thread(target=worker, args=(t,)) for t in range(8)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    check(not errors, "多线程交替调用结果与单线程一致" + (f"（{errors[:2]}）" if errors else ""))


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("dll", type=Path, help="待验证的 chanlun_tdx.dll")
    ap.add_argument("--pe-only", action="store_true", help="只读 PE，不加载（非本机位数）")
    ap.add_argument("--arch", choices=["x86", "x64"], help="校验 PE 目标位数")
    args = ap.parse_args()
    if not args.dll.is_file():
        print(f"找不到文件: {args.dll}")
        return 2
    check_pe(args.dll, args.arch)
    if not args.pe_only:
        check_runtime(args.dll)
    print()
    if FAIL:
        print("结果: FAIL")
        for x in FAIL:
            print("  -", x)
        return 1
    print("结果: 全部通过 ✓")
    return 0


if __name__ == "__main__":
    sys.exit(main())
