#!/usr/bin/env python
# -*- coding: utf-8 -*-
"""chanlun-tdx 提交前静态校验：Rust 括号平衡 / 公式结构 / mark 越界 / 忽略规则 / 凭证 / Action 固定 SHA。"""
import re
import pathlib
import sys

# Windows 控制台默认 cp1252/cp936，中文输出会 UnicodeEncodeError；统一强制 UTF-8
if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8")

ROOT = pathlib.Path(__file__).resolve().parent.parent
FAIL = []


def git_ignored(rel: str) -> bool:
    import subprocess
    r = subprocess.run(["git", "check-ignore", "-q", rel], cwd=str(ROOT), capture_output=True)
    return r.returncode == 0


def rust_files() -> list:
    """仓库里的全部 Rust 源文件（含尚未 `git add` 的新文件），跳过被 .gitignore 忽略的
    调试文件（如 tests/dbg.rs）。硬编码清单会漏掉后来新增的测试文件。"""
    import subprocess
    files = sorted(
        str(p.relative_to(ROOT)).replace("\\", "/")
        for d in ("src", "tests", "benches")
        for p in (ROOT / d).rglob("*.rs")
    )
    if not files:
        return ["src/lib.rs", "src/chan.rs"]
    if (ROOT / ".git").exists():
        files = [f for f in files if not git_ignored(f)]
    return files


RUST_FILES = rust_files()


def strip_rust(src: str) -> str:
    """去掉注释与字符串/字符字面量，只留代码——括号计数才不会被它们里面的括号干扰。

    逐字符状态机处理转义。旧做法是「正则先删注释、再删字符串」，两者互相误伤：
    字符串里的 `//`（如 URL）会被当成注释起点，注释里的引号又会被当成字符串起点。
    """
    out = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        two = src[i : i + 2]
        if two == "//":  # 行注释（含 /// 与 //! 文档注释）
            j = src.find("\n", i)
            i = n if j < 0 else j  # 保留换行
        elif two == "/*":  # 块注释，可嵌套
            depth, i = 1, i + 2
            while i < n and depth:
                if src.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif src.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    i += 1
        elif c in "rb" and not (out and (out[-1].isalnum() or out[-1] == "_")) and re.match(
            r'#*"', src[i + 1 : i + 40]
        ):  # 原始字符串 r"…" / r#"…"#（前一个字符不能是标识符字符，排除 var/for 等）
            m = re.match(r'#*"', src[i + 1 :])
            close = '"' + m.group(0)[:-1]
            j = src.find(close, i + 1 + len(m.group(0)))
            i = n if j < 0 else j + len(close)
        elif c == '"' or c == "'":
            q = c
            if q == "'" and not re.match(r"(\\.|[^\\'])'", src[i + 1 :]):
                out.append(c)  # 生命周期标注（'a / 'static），不是字符字面量
                i += 1
                continue
            i += 1
            while i < n:  # 普通字符串 / 字符字面量：走到未转义的同类引号
                if src[i] == "\\":
                    i += 2
                elif src[i] == q:
                    i += 1
                    break
                else:
                    i += 1
        else:
            out.append(c)
            i += 1
    return "".join(out)


def check_rust_balance():
    print("=== 1) Rust 括号平衡（状态机去注释/字符串）===")
    for p in RUST_FILES:
        code = strip_rust((ROOT / p).read_text(encoding="utf-8"))
        pairs, min_depth = (("{", "}"), ("(", ")"), ("[", "]")), 0
        for a, b in pairs:
            if code.count(a) != code.count(b):
                FAIL.append(f"{p} {a}{b} 不平衡 {code.count(a)}/{code.count(b)}")
        # 只数个数会漏掉 "}…{" 这类先闭后开；逐步求深度，任何时刻都不得为负
        depth = 0
        for ch in code:
            depth += (ch in "({[") - (ch in ")}]")
            min_depth = min(min_depth, depth)
        if min_depth < 0:
            FAIL.append(f"{p} 括号先闭后开（最小深度 {min_depth}）")
        print(f"  {p}: braces={code.count('{')} parens={code.count('(')} 最小深度={min_depth}")


def check_formulas():
    print("=== 2) 公式结构（注释不嵌套 / 语句以 ; 结尾）===")
    for f in sorted((ROOT / "formulas").glob("*.txt")):
        t = f.read_text(encoding="utf-8")
        depth = mx = 0
        for ch in t:
            if ch == "{":
                depth += 1
                mx = max(mx, depth)
            elif ch == "}":
                depth -= 1
        body = re.sub(r"\{[^}]*\}", "", t)
        bad = [l for l in body.splitlines() if l.strip() and not l.strip().endswith(";")]
        status = "OK" if (mx <= 1 and not bad) else "FAIL"
        if status == "FAIL":
            FAIL.append(f"{f.name} 嵌套深度={mx} 未以;结尾={len(bad)}")
        print(f"  {f.name}: 嵌套深度={mx}(须<=1) 未以;结尾={len(bad)} -> {status}")


def check_marks():
    print("=== 3) 公式调用 mark vs DLL 注册表 ===")
    src = (ROOT / "src/lib.rs").read_text(encoding="utf-8")
    # 只取有实现函数的项；n_func_mark: 0 / None 是数组终止哨兵，不算功能 mark。
    # \s* 容忍 rustfmt 把 struct 字面量折成多行的写法（正则不能依赖源码行格式）
    pairs = re.findall(r"n_func_mark:\s*(\d+),\s*p_call_func:\s*Some", src)
    reg = {int(x) for x in pairs}
    print(f"  DLL 注册: {sorted(reg)}")
    if reg != set(range(1, 21)):
        FAIL.append(f"DLL 注册 mark 异常: {sorted(reg)} (期望 1..20)")
    if re.search(r"n_func_mark:\s*0,\s*p_call_func:\s*None", src) is None:
        FAIL.append("缺少终止哨兵项 n_func_mark: 0 / None")
    for f in sorted((ROOT / "formulas").glob("*.txt")):
        t = re.sub(r"\{[^}]*\}", "", f.read_text(encoding="utf-8"))
        used = sorted({int(x) for x in re.findall(r"TDXDLL1\(\s*(\d+)", t)})
        over = [u for u in used if u not in reg]
        if over:
            FAIL.append(f"{f.name} mark 越界: {over}")
        print(f"  {f.name}: mark={used} 越界={'无' if not over else over}")


def check_var_defs():
    print("=== 4) 公式变量定义完整性 ===")
    ID = r"[A-Za-z_\u4e00-\u9fff][A-Za-z0-9_\u4e00-\u9fff]*"
    BUILTIN = set("""TDXDLL1 TDXDLL2 TDXDLL3 TDXDLL4 HIGH LOW CLOSE OPEN VOL V C O H L
REF REFX BARSLAST BARSCOUNT SUM COUNT HHV LLV MA EMA SMA ABS MAX MIN IF IFF DRAWNULL
DRAWICON DRAWTEXT DRAWLINE STICKLINE POLYLINE DRAWBAND NAMELIKE AND OR NOT
COLORRED COLORGREEN COLORBROWN COLORYELLOW COLORMAGENTA COLORLIBLUE COLORWHITE COLORGRAY
COLOR404040 COLORFF8000 DOTLINE LINETHICK1 LINETHICK2 LINETHICK3 LINETHICK4 LINETHICK5
NODRAW CIRCLEDOT STICK VOLUME FINANCE DYNAINFO INBLOCK STRFIND BETWEEN EXIST EVERY
RANGE CROSS LONGCROSS TFILTER FILTER BACKSET""".split())
    for f in sorted((ROOT / "formulas").glob("*.txt")):
        t = re.sub(r"\{[^}]*\}", "", f.read_text(encoding="utf-8"))
        t = re.sub(r"'[^']*'", "''", t)
        defs = set(re.findall(r"(?:^|;)\s*(" + ID + r")\s*:=", t, re.M))
        outs = set(re.findall(r"(?:^|;)\s*(" + ID + r")\s*:", t, re.M))
        defined = defs | outs
        used = set(re.findall(ID, t))
        unknown = sorted(x for x in used if x not in defined and x not in BUILTIN)
        if unknown:
            FAIL.append(f"{f.name} 未定义标识符: {unknown}")
        print(f"  {f.name}: 定义 {len(defined)} 个, 未定义={'无' if not unknown else unknown}")


def check_ignore():
    print("=== 5) 忽略规则（子进程调用 git check-ignore）===")
    import subprocess

    def ignored(rel):
        r = subprocess.run(
            ["git", "check-ignore", "-q", rel], cwd=str(ROOT),
            capture_output=True,
        )
        return r.returncode == 0

    must_ignore = [
        "PLAN.md", "docs/formulas.md", "docs/semantics.md",
        "docs/dll-usage.md", "REPORT.md", "overview.md",
        "handoffs/x.md", "评估报告.md", "投顾分析报告.md",
    ]
    must_keep = [
        "src/lib.rs", "src/chan.rs", "README.md", "AGENTS.md",
        "Cargo.toml", "Cargo.lock", ".cargo/config.toml",
        "tests/parity.rs", "tests/perf.rs", "tests/oracle.rs",
        "tests/common/mod.rs", "tests/common/oracle.rs",
        "tests/fixtures/oracle_strokes.json",
        ".github/workflows/build.yml", ".github/workflows/cache-clean.yml",
        "tools/precheck.py", "tools/smoke_dll.py", "tools/gen_fixture.py",
        "tools/gen_oracle_fixture.py",
        "formulas/缠论主图显示.txt", "formulas/缠论条件选股.txt",
        "formulas/缠论力度副图.txt",
    ]
    for x in must_ignore:
        if not ignored(x):
            FAIL.append(f"应忽略但未忽略: {x}")
        print(f"  忽略 {x}: {'OK' if ignored(x) else 'FAIL'}")
    for x in must_keep:
        if ignored(x):
            FAIL.append(f"被误忽略: {x}")
        print(f"  保留 {x}: {'FAIL 被误忽略' if ignored(x) else 'OK'}")


def check_not_usage():
    """通达信的 NOT 不能作用于单个变量/表达式（会报「某个操作数没有相应的操作符匹配」）。
    合法写法：X=0（取反）、NOT(A AND B) 这类整体表达式在部分版本可用但仍不推荐。
    这里拦截 NOT 后紧跟 变量名 或 ( 的写法。"""
    print("=== 7) 公式 NOT 用法（通达信不允许 NOT 作用于单个操作数）===")
    # 通达信里 NOTEXT_xxx 是合法的输出前缀（NOTEXT_BZG 等），NOT 只是词的一部分。
    # 判据：NOT 之后必须紧跟空白或 ( 才是运算符；NOTEXT 这类连写不算。
    # 合法取反写法：X=0。本检查拦截 NOT X / NOT(X) 这类单操作数形态。
    pat = re.compile(
        r"(?<![A-Za-z0-9_\u4e00-\u9fff])NOT(?![A-Za-z0-9_\u4e00-\u9fff])\s*[(]?\s*"
        r"([A-Za-z_\u4e00-\u9fff][A-Za-z0-9_\u4e00-\u9fff]*)"
    )
    for f in sorted((ROOT / "formulas").glob("*.txt")):
        t = f.read_text(encoding="utf-8")
        body = re.sub(r"\{[^}]*\}", "", t)  # 去注释块
        lines = body.splitlines()
        hits = []
        for i, l in enumerate(lines, 1):
            for m in pat.finditer(l):
                frag = m.group(0)
                # 排除 NOT(A OR B) / NOT(B1V OR B2V) 这类括号内为复合表达式的情况：
                # 括号内若含运算符（AND/OR/>/</=/+/-），按整体表达式处理，不改。
                inner = l[m.start():]
                if "(" in inner:
                    depth, j = 0, inner.find("(")
                    k = j
                    while k < len(inner):
                        if inner[k] == "(":
                            depth += 1
                        elif inner[k] == ")":
                            depth -= 1
                            if depth == 0:
                                break
                        k += 1
                    seg = inner[j:k + 1]
                    if re.search(r"\b(AND|OR)\b|[<>=+\-*/]", seg):
                        continue  # 整体表达式取反，部分版本可用，不拦
                hits.append((i, l.strip(), frag))
        if hits:
            FAIL.append(f"{f.name} 存在可疑 NOT 用法 {len(hits)} 处")
        print(f"  {f.name}: 可疑 NOT 用法={'无' if not hits else len(hits)}")
        for i, l, frag in hits[:6]:
            print(f"      L{i}: {frag}  <- 建议改写为 X=0")


def check_no_report_tracked():
    print("=== 6) 版本库内不得存在报告类文件 ===")
    import subprocess

    # 已跟踪 + 尚未 add 的新文件（排除被忽略的）：凭证/报告检查要赶在 `git add` 之前生效
    r = subprocess.run(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard"],
        cwd=str(ROOT), capture_output=True, text=True,
    )
    tracked = [l.strip() for l in r.stdout.splitlines() if l.strip()]
    bad = [
        f for f in tracked
        if re.search(r"(report|报告|handoffs|overview)", f, re.I) or f.startswith(("docs/", "PLAN"))
    ]
    if bad:
        FAIL.append(f"版本库内仍有报告/规划文件: {bad}")
    print(f"  跟踪+待添加文件数={len(tracked)}, 疑似报告/规划文件={'无' if not bad else bad}")
    return tracked


def check_formula_refs():
    """公式文件会整段粘贴给通达信用户；`docs/`、`handoffs/` 等内部文档不入库，
    注释里指向它们的引用对仓库读者是死链。"""
    print("=== 9) 公式注释不得引用不入库的内部文档 ===")
    pat = re.compile(r"docs/|handoffs/|REPORT\.md|PLAN\.md")
    for f in sorted((ROOT / "formulas").glob("*.txt")):
        t = f.read_text(encoding="utf-8")
        hits = [i for i, l in enumerate(t.splitlines(), 1) if pat.search(l)]
        if hits:
            FAIL.append(f"{f.name} 注释引用内部文档: 行 {hits}")
        print(f"  {f.name}: 内部文档引用={'无' if not hits else hits}")


def check_no_secrets(tracked):
    """本项目用 PAT 推送 GitHub；凭证一旦进了提交，公开仓库 = 立刻泄露（删提交也来不及）。"""
    print("=== 8) 凭证扫描（跟踪/待添加文件中不得出现 token / 私钥）===")
    pat = re.compile(
        r"gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}"
        r"|AKIA[0-9A-Z]{16}|-----BEGIN [A-Z ]*PRIVATE KEY-----"
    )
    hits = []
    for f in tracked:
        try:
            text = (ROOT / f).read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        m = pat.search(text)
        if m:
            hits.append(f"{f}（{m.group(0)[:8]}…）")
    if hits:
        FAIL.append(f"跟踪文件中疑似含凭证: {hits}")
    print(f"  疑似凭证={'无' if not hits else hits}")


def check_actions_pinned():
    """标签/分支可以被上游重新指向：写 `uses: x/y@v4` 等于每次运行都执行上游「当天」的代码，
    而工作流拿的是仓库的写权限（发布作业 contents: write）。固定到 commit SHA 后，换代码
    只剩「改 SHA」这一种可见改动。"""
    print("=== 10) GitHub Actions 必须固定到 commit SHA ===")
    wf = sorted(p for ext in ("*.yml", "*.yaml") for p in (ROOT / ".github/workflows").glob(ext))
    if not wf:
        FAIL.append(".github/workflows 下没有工作流文件")
    for f in wf:
        uses = [
            (i, m.group(1))
            for i, l in enumerate(f.read_text(encoding="utf-8").splitlines(), 1)
            if (m := re.match(r"\s*-?\s*uses:\s*(\S+)", l))
        ]
        bad = [f"L{i} {u}" for i, u in uses if not re.fullmatch(r"[\w.-]+/[\w.-]+@[0-9a-f]{40}", u)]
        if bad:
            FAIL.append(f"{f.name} 未固定 SHA: {bad}")
        print(f"  {f.name}: uses {len(uses)} 处, 未固定={'无' if not bad else bad}")


if __name__ == "__main__":
    check_rust_balance()
    check_formulas()
    check_marks()
    check_var_defs()
    check_ignore()
    tracked = check_no_report_tracked()
    check_not_usage()
    check_no_secrets(tracked)
    check_formula_refs()
    check_actions_pinned()
    print()
    if FAIL:
        print("结果: FAIL")
        for x in FAIL:
            print("  -", x)
        sys.exit(1)
    print("结果: 全部通过 ✓")
