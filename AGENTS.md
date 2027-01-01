# AGENTS.md

基于 YuYuKunKun/chanlun.py（MIT）缠论算法，移植为通达信（TDX）Rust 插件 DLL 的项目。

## 长期规则

- 语言使用 Rust（核心算法在 `src/chan.rs`，TDX FFI 在 `src/lib.rs`）。
- 算法口径以本地 `docs/semantics.md` 为准（该文档不入库）。算法改动前后都要重跑 `cargo test --test parity` 与 `cargo test --test oracle`：分型/笔/中枢/MACD 与 chan.py 逐项对齐，线段为结构不变量验证。parity 夹具只有 600~800 根，区分不出流式笔划分的细节；oracle 夹具是 2 万根级大样本（`tests/fixtures/oracle_strokes.json`，由 `python -I tools/gen_oracle_fixture.py <chan.py 目录>` 运行参考实现生成，行情发生器与 `tests/common/oracle.rs` 逐位一致，改一端必须同步另一端）。
- 基本约定：不提交 `target/`、`tools/.venv/`、任何 `*.dll` 构建产物、任何凭证（`.env`、`ghp_*`、私钥）。
- commit message 用中文 + `M<编号>` 前缀（延续 M1…M14 风格），一条逻辑单元一次提交。
- 发布用的 DLL 由 GitHub Actions 构建（`push main` 出构建产物，`push v* 标签` 发布到 Releases）。本地构建只用于自测，不作为发布物。

## 不可破坏的约束（每一条都对应一次真实事故或已验证的缺陷）

- `PluginTCalcFuncInfo` 必须是 `#[repr(C, packed(1))]` 的「u16 mark + 函数指针」两字段，末项 mark=0 哨兵。非 packed 布局会让通达信读到 padding 后跳转非法地址、整进程退出（v0.1.x 事故）。
- `[profile.release]` 的 `panic = "unwind"` 与 `overflow-checks = true` 不可关闭：前者是 `catch_unwind` FFI 防护的前提，后者让整数溢出被接住并降级为全零，而不是静默回绕后输出错位标记。
- `.cargo/config.toml` 的 `+crt-static` 不可删除：否则 DLL 依赖 `VCRUNTIME140.dll`，没装 VC++ 运行库的机器上通达信加载失败（v0.2.1 及更早的发布物都有此问题）。
- 所有计算必须经 `run_calc` 入口：输入先过 `sanitize`（非法 bar 剔除，不是置 0），全程在 `catch_unwind` 内。不要新增裸的 `extern "C"` 计算导出。
- 改 mark 表（增删/换号）必须同步四处：`src/lib.rs` 的 `mark` / `FUNC_TABLE` / `FUNC_COUNT`、`formulas/*.txt`、README 函数表、`tools/precheck.py` 的期望集合。
- 公式里不要写 `NOT X` / `NOT(X)`（通达信报「操作数没有相应的操作符匹配」），取反一律写 `X=0`（precheck 第 7 项拦截）。
- 笔划分只能是 chan.py 流式 `笔.分析` 的事件回放直译（`build_strokes` → `stroke_events` + 显式任务栈），不得为性能改回「终态分型单遍扫描」近似：旧近似在 parity 夹具上全对，但与 oracle 夹具 35 例有 18 例不同、300 根的随机序列也有约四成不同（与长度无关），2 万根随机序列上 0/15 一致，约 0.4% 的序列活锁后 `break` 返回被截断的笔。分析任务数超限必须 panic（由 `catch_unwind` 兜底成全零），不得静默返回部分结果。
- 结果缓存必须**逐位**比较原始输入才算命中（`src/lib.rs` 的 `Entry::matches`），不得只比较哈希/指纹：碰撞会让一只股票直接拿到另一份输入的输出，且不报错。

## 工作约定

- 开始任何任务前先跑质量门禁确认基线：
  `cargo fmt --check && cargo clippy --all-targets -- -D warnings && python tools/precheck.py && cargo test && cargo test --release -- --ignored`
- 修改前先读相关文件，不要凭猜测改代码；`src/chan.rs` 里每个函数注释都带 chan.py 原文行号，改前对照。
- `build_strokes(bars, ks)` 的两条不变量：① `stroke_events` 回放的末根缠K实时轨迹必须与 `merge_and_mark` 的批处理结果一致（合并方向判定共用 `merge_contain`，debug 构建有 `debug_assert` 校验），改合并逻辑必须两处同步；② 分型对象的时间戳是**构造时的缓存值**（chan.py `分型模式=True`），`AFx.ts` 不能换成按下标比较。回放里的遍历一律以「此刻的末根缠K」`live.l` 为界，扫到终态 `ks.len()` 会退化成每根K线 O(n)。
- 动了 `src/` 之后，对 CI 产出的 DLL 跑 `python tools/smoke_dll.py <dll> --arch x64|x86`。这是真 DLL 层的验证（加载、读函数表、整行重写、缓存串扰、依赖与位数），`cargo test` 覆盖不到；同时补跑 32 位组合（x86 发布物同款）：`cargo test --release --target i686-pc-windows-msvc`，本机没有 MSVC 时用 `i686-unknown-linux-gnu` 代替。
- `.github/workflows` 里的第三方 Action 必须固定到 commit SHA（行尾注释写版本号，precheck 第 10 项拦截未固定的写法）；`dtolnay/rust-toolchain` 固定 SHA 后不再按引用名选工具链，必须显式写 `toolchain:` 输入。本机跑不了 GitHub Actions：改完工作流至少跑 `python tools/precheck.py`，并用 PyYAML 解析一遍确认语法。
- 调试临时文件（如 `tests/dbg.rs`）不入库，交付前清理；交付后本地 `cargo clean`。
- 不主动 commit/push；push 到 GitHub 需用户确认后再做，且 PAT 不落盘入库（只出现在临时 git 命令里）。
- `REPORT.md`、`PLAN.md`、`docs/` 与 `handoffs/` 为内部文档，不入库（见 `.gitignore`）；状态同步以本地会话为准。

## Current Handoff

- Latest: `handoffs/2026-12-26-094957-third-review-stroke-oracle/HANDOFF.md`
- Branch: main
- Status: 第三轮审查（笔划分对齐 chan.py）的交接；提交与发布状态见 HANDOFF.md 的「当前状态摘要」

任何 agent 开始工作前，先读上面的 HANDOFF.md。这份指针由 orbital_handoff 维护，手工交接时请同步更新。
