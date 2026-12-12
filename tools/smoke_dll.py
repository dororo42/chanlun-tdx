#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""对编译产物 DLL 做冒烟验证——按通达信的方式加载并调用，而不是只测 rlib。

用法：
    python tools/smoke_dll.py <chanlun_tdx.dll>              # 依赖 + 协议 + 计算 + 并发
    python tools/smoke_dll.py <chanlun_tdx.dll> --pe-only    # 只读 PE（给非本机位数的 DLL 用）

cargo test 跑的是 rlib；通达信实际加载的是 DLL，此前几次崩溃（结构体布局、缺运行库）
都只有加载真 DLL 才能暴露。检查项：
  1. 依赖  ：导入表不得出现 VC++ 运行库（VCRUNTIME140/MSVCP140 等）——用户机器没装
              VC++ Redistributable 时通达信会加载失败（32 位通达信更常见）；
  2. 导出  ：RegisterTdxFunc 必须导出；
  3. 协议  ：RegisterTdxFunc 回写函数表地址；按 C 端 packed 布局逐项读表，
              mark 1..20 连续、函数指针非空、以 mark=0 结尾（与通达信读表方式一致）；
  4. 计算  ：20 路 mark 在 正常 / 全非法 / 零长度 / 空指针 输入下不崩、输出有限且写满；
  5. 空洞  ：含非法 bar 的序列，有效位置的输出 == 去掉该 bar 的输出；
  6. 并发  ：多线程交替调用，结果与单线程逐位一致。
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

FAIL = []


def check(ok, msg):
    print(f"  [{'OK' if ok else 'FAIL'}] {msg}")
    if not ok:
        FAIL.append(msg)


# ---------------------------------------------------------------- PE 解析

def pe_info(path):
    """返回 (导入的 DLL 名列表, 导出的函数名列表)。只依赖标准库。"""
    b = Path(path).read_bytes()
    pe = struct.unpack_from("<I", b, 0x3C)[0]
    if b[pe : pe + 4] != b"PE\0\0":
        raise ValueError(f"{path} 不是 PE 文件")
    nsec = struct.unpack_from("<H", b, pe + 6)[0]
    optsz = struct.unpack_from("<H", b, pe + 20)[0]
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
    return imports, exports


# ---------------------------------------------------------------- 通达信调用协议

class PluginTCalcFuncInfo(ctypes.Structure):
    """#pragma pack(1) struct { WORD nFuncMark; pPluginFUNC pCallFunc; }"""

    _pack_ = 1
    _fields_ = [("nFuncMark", ctypes.c_uint16), ("pCallFunc", ctypes.c_void_p)]


# extern "C" = __cdecl（32 位上不能用 WINFUNCTYPE，那是 __stdcall）
REGISTER = ctypes.CFUNCTYPE(ctypes.c_int32, ctypes.POINTER(ctypes.c_void_p))
FP = ctypes.POINTER(ctypes.c_float)
CALC = ctypes.CFUNCTYPE(None, ctypes.c_int32, FP, FP, FP, FP)


def load_table(path):
    """加载 DLL → RegisterTdxFunc → 按通达信方式读表，返回 {mark: 函数指针}"""
    dll = ctypes.CDLL(str(Path(path).resolve()))
    register = REGISTER(("RegisterTdxFunc", dll))
    p = ctypes.c_void_p()
    if register(ctypes.byref(p)) != 1 or not p:
        raise RuntimeError("RegisterTdxFunc 未返回 1 或未回写函数表地址")
    table = ctypes.cast(p, ctypes.POINTER(PluginTCalcFuncInfo))
    marks = {}
    for i in range(64):  # 通达信也是读到 mark=0 为止；上限防脏数据死循环
        info = table[i]
        if info.nFuncMark == 0:
            break
        if not info.pCallFunc:
            raise RuntimeError(f"mark {info.nFuncMark} 的函数指针为空")
        marks[info.nFuncMark] = CALC(info.pCallFunc)
    else:
        raise RuntimeError("函数表没有以 mark=0 结尾")
    if sorted(marks) != list(range(1, MARK_COUNT + 1)):
        raise RuntimeError(f"函数表 mark 异常: {sorted(marks)}（期望 1..{MARK_COUNT}）")
    return dll, marks


def f32buf(values):
    """Python float 序列 → float32 缓冲区（与通达信传入的精度一致）"""
    a = array.array("f", values)
    return (ctypes.c_float * len(a)).from_buffer_copy(a.tobytes())


def call(calc, hi, lo, cl, out=None, n=None):
    n = len(hi) if n is None else n
    out = (ctypes.c_float * max(n, 1))() if out is None else out
    calc(n, out, hi, lo, cl)
    a = array.array("f")
    a.frombytes(bytes(out)[: 4 * n])
    return a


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


def all_marks(marks, hi, lo, cl):
    return {m: call(f, hi, lo, cl).tolist() for m, f in marks.items()}


# ---------------------------------------------------------------- 检查项

def check_pe(path):
    print("=== 1) PE 依赖 / 导出 ===")
    imports, exports = pe_info(path)
    bad = [d for d in imports if VC_RUNTIME.match(d)]
    print(f"  导入 ({len(imports)}): {', '.join(imports)}")
    check(not bad, f"不依赖 VC++ 运行库（发现: {bad}）" if bad else "不依赖 VC++ 运行库")
    check("RegisterTdxFunc" in exports, "导出 RegisterTdxFunc")


def check_runtime(path):
    print("=== 2) 加载 / 函数表 ===")
    dll, marks = load_table(path)  # noqa: F841 —— 持有引用，防止 DLL 被卸载
    check(True, f"加载并注册成功，mark 1..{MARK_COUNT} 函数指针非空")

    print("=== 3) 计算（正常 / 全非法 / 零长度 / 空指针）===")
    n = 800
    hi, lo, cl = (f32buf(x) for x in synth(n))
    rows = all_marks(marks, hi, lo, cl)
    check(all(len(r) == n for r in rows.values()), "20 路输出长度 == DataLen")
    check(
        all(math.isfinite(v) for r in rows.values() for v in r),
        "正常行情输出全部为有限值",
    )
    strokes = sum(1 for v in rows[3] if v != 0.0)
    check(strokes >= 10, f"正常行情识别出笔端点（{strokes} 个）")

    for label, bad in [("置 0", 0.0), ("NaN", float("nan")), ("Inf", float("inf"))]:
        z = f32buf([bad] * n)
        got = all_marks(marks, z, z, z)
        check(
            all(v == 0.0 for r in got.values() for v in r),
            f"全非法行情（{label}）输出全零、不崩",
        )

    marks[1](0, (ctypes.c_float * 1)(), hi, lo, cl)
    marks[1](n, None, hi, lo, cl)
    marks[1](n, (ctypes.c_float * n)(), None, lo, cl)
    check(True, "DataLen=0 / 空指针 安全返回")

    print("=== 4) 非法 bar 空洞不变量 ===")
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

    print("=== 5) 并发隔离 ===")
    base = (hi, lo, cl)
    sets = [
        tuple(f32buf(x[:: 1 + s]) for x in base)  # 不同长度 → 不同数据
        for s in range(1, 6)
    ]
    expected = [all_marks(marks, *s) for s in sets]
    errors = []

    def worker(t):
        try:
            for rnd in range(25):
                s = (rnd * 2 + t) % len(sets)
                got = all_marks(marks, *sets[s])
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
    args = ap.parse_args()
    if not args.dll.is_file():
        print(f"找不到文件: {args.dll}")
        return 2
    check_pe(args.dll)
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
