# chanlun-tdx

基于 [YuYuKunKun/chanlun.py](https://github.com/YuYuKunKun/chanlun.py)（MIT）缠论算法，移植为**通达信（TDX）Rust 插件 DLL**。

## 功能

- 缠论核心：K线合并 → 分型 → 笔 → 笔中枢 → 线段 → 线段中枢 → 买卖点 → MACD 背驰
- 20 路输出（mark 1-20），覆盖分型/笔/线段/中枢/1/2/3 类买卖点/盘整背驰
- 双平台 DLL：Windows 32 位（x86）+ 64 位（x64），静态链接运行库，不依赖 VC++ Redistributable
- 三套通达信公式：主图叠加显示 + 条件选股 + 力度副图（v2.0 起）

## 下载与安装

1. 从 [Releases](https://github.com/dororo42/chanlun-tdx/releases) 下载**与通达信位数一致**的 DLL：

   | 文件 | 适用 |
   |---|---|
   | `chanlun_tdx_x64.dll` | 64 位通达信 |
   | `chanlun_tdx_x86.dll` | 32 位通达信（多数券商定制版是 32 位） |

   > 不确定位数：打开任务管理器 → 详细信息，进程名带「32 位」后缀的就是 32 位。位数不匹配会加载失败。

2. 把 DLL 改名为 `chanlun_tdx.dll`，放到通达信安装目录的 `T0002\dlls\`（没有该目录就新建）：

   ```
   C:\new_tdx\T0002\dlls\chanlun_tdx.dll
   ```

3. 打开通达信 → 功能 → 公式系统 → 公式管理器（`Ctrl+F`）→ 左侧「DLL 函数」→「绑定 DLL 函数」→ 在**绑定 1** 处选择该文件 → 确定。

   > 绑定到 1 号位，公式里才认 `TDXDLL1(...)`。占用时可绑到 2/3/4 号位，并把公式里的 `TDXDLL1` 相应改成 `TDXDLL2` 等。

4. 在公式管理器里「新建」，按表格把 `formulas/` 下对应 txt 的内容整段粘贴进去并保存：

   | 文件 | 建议公式名 | 类型 | 作用 |
   |---|---|---|---|
   | `formulas/缠论主图显示.txt` | `CLZT` | 技术指标公式 → 勾选「主图叠加」 | 笔/线段/中枢/买卖点/力度背驰 叠加显示 |
   | `formulas/缠论条件选股.txt` | `CLXG` | 条件选股公式 | 二买/三买 + 力度背驰 + 未被破坏 |
   | `formulas/缠论力度副图.txt` | `CLLD` | 技术指标公式 → 副图 | 笔/段 幅度·天数·力度 与背驰 |

   三个公式互相独立，可以只导入需要的那个。公式开头有中文注释块，说明口径、显示开关与备选条件。

5. 使用：个股 K 线图输入公式名 `CLZT` 回车；选股用 功能 → 选股器 → 条件选股 → 选 `CLXG`。

主图公式顶部有 7 个显示开关（置 1 开 / 置 0 关）：`SHOW_FX`、`SHOW_BI`、`SHOW_BZS`、`SHOW_XD`、`SHOW_XZS`、`SHOW_MMD`、`SHOW_BC`。

## DLL 函数表（mark → 输出）

公式调用方式：`TDXDLL1(Mark, HIGH, LOW, CLOSE)`。

| Mark | 输出 | Mark | 输出 |
|---|---|---|---|
| 1 | 分型标记（顶=1 底=-1） | 11 | 三买 |
| 2 | 分型价格 | 12 | 三卖 |
| 3 | 笔端点标记 | 13 | 二买 |
| 4 | 笔端点价格 | 14 | 二卖 |
| 5 | 笔中枢 ZG | 15 | 一买 |
| 6 | 笔中枢 ZD | 16 | 一卖 |
| 7 | 笔中枢起点（首根=1） | 17 | 盘整背驰 |
| 8 | 线段端点标记 | 18 | 线段中枢 ZD |
| 9 | 线段端点价格 | 19 | 笔中枢起止（首根=1 末根=-1） |
| 10 | 线段中枢 ZG | 20 | 线段中枢起止（首根=1 末根=-1） |

## 已知边界

- **对齐范围**：分型 / 笔 / 笔中枢 / MACD 与 chan.py 逐项对齐——`tests/parity.rs` 的小样本夹具，外加 `tests/oracle.rs` 的参考实现夹具（35 个序列，以 2 万根级为主，共 8000 余笔；chan.py 流式笔划分逐笔一致）。线段只复刻了批处理主流程，未复刻 chan.py 的流式修正（缺口突破、穿刺等），拆分结果在震荡行情下会有出入，测试以结构不变量校验。
- **尾部信号会重绘**：买卖点标在笔端点上，而右端未走完的笔会随新数据变化。选股公式里尾部的二买/三买属于「待确认」信号，次日可能消失。
- **异常数据**：NaN / Inf / 非正价格的 K 线不参与计算（该位置输出 0），停牌、缺数的品种不会画出通向 0 轴的笔。
- **选股耗时**：全市场逐只全量重算，约 30 秒 - 3 分钟，属正常。
- **超长序列**：全量重算约 0.5 微秒/根、峰值内存约 200 字节/根（100 万根 ≈ 0.5 秒 / 210 MB）。同一组输入的 20 路调用只算一次，其余走缓存；32 位通达信加载几百万根K线时可能内存不足，大块内存申请失败时 DLL 整行输出 0，不会直接让通达信退出。

## 常见问题

- **公式不显示、输出全是 0**：依次检查 ① DLL 是否在 `T0002\dlls\` 下并已在公式管理器里绑定（公式里写的是 `TDXDLL1`，绑到 2 号位就要把公式改成 `TDXDLL2`）；② DLL 位数与通达信是否一致；③ 换过 DLL 后是否重启了通达信——已加载的 DLL 不能热替换。另外K线太少（不足 5 根缠K）时本来就没有笔和中枢。
- **提示「某个操作数没有相应的操作符匹配」**：公式里用了 `NOT X`。通达信的 `NOT` 不能作用于单个操作数，取反一律写 `X=0`（本仓库公式已避开，自己改公式时注意）。
- **主图被压成一条带，或多出一条通向 0 轴的线**：旧版主图公式在没有中枢的K线上把 0 画了出来。用当前的 `formulas/缠论主图显示.txt` 重新粘贴公式即可（中枢轨线已加 `>0` 过滤），不需要换 DLL。
- **加载 DLL 报错**：先确认用的是 Releases 里的 DLL（本地 mingw 编译的产物不是发布物），位数与通达信一致。仍有问题就解除绑定、移走 DLL、重启通达信，再到 [Issues](https://github.com/dororo42/chanlun-tdx/issues) 反馈通达信版本与位数。
- **和别的缠论软件画出来的笔不一样**：分型与笔以 chan.py 默认配置为准；不同软件的包含处理、成笔规则各不相同，口径不同属正常。
- **最后一个买卖点第二天消失了**：尾部信号重绘，见「已知边界」。

## 开发

```bash
cargo build --release --target x86_64-pc-windows-msvc    # 64 位 DLL
cargo build --release --target i686-pc-windows-msvc      # 32 位 DLL
```

`.cargo/config.toml` 为两个 MSVC 目标开启了 `+crt-static`（静态 CRT），请保留——去掉后 DLL 会依赖 `VCRUNTIME140.dll`，没装 VC++ 运行库的机器上通达信加载失败。

质量门禁（与 CI 一致）：

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings
python tools/precheck.py                                   # 公式结构 / mark 越界 / 凭证扫描 / Action 固定 SHA
cargo test && cargo test --release                         # debug + 发布 profile（含 parity、oracle）
cargo test --release --target i686-pc-windows-msvc         # 32 位 + 发布 profile：x86 发布物的组合
cargo test --release --test perf -- --ignored              # 性能护栏：10 万根K线
python tools/smoke_dll.py target/x86_64-pc-windows-msvc/release/chanlun_tdx.dll --arch x64
```

没有 MSVC 工具链时，32 位这一行在 Linux 上可以用 `rustup target add i686-unknown-linux-gnu` 后跑 `cargo test --release --target i686-unknown-linux-gnu` 代替（`usize` 同为 32 位、`overflow-checks` 同样生效）。

`tests/fixtures/oracle_strokes.json` 是 chan.py 参考实现在 35 个合成序列（2 万根级为主，共 8000 余笔）上的笔端点，由 `python -I tools/gen_oracle_fixture.py <chan.py 所在目录>` 生成；行情发生器在 `tests/common/oracle.rs` 里逐位复现。跟进 chan.py 上游版本后重新生成并跑 `cargo test --test oracle`。

`tools/smoke_dll.py` 按通达信的方式加载**编译出的 DLL**（读函数表、逐路调用、并发），并检查它不依赖 VC++ 运行库——`cargo test` 只覆盖 rlib，DLL 层的问题要靠它。调用前输出缓冲区预填 NaN（整行必须被重写，全零也得是「写出来的 0」）；同一长度的不同行情、整体 ×2 的行情交替调用，查缓存串扰；`--arch` 核对 PE 位数。

发布约束（`Cargo.toml` 的 `[profile.release]`）：`panic = "unwind"` 与 `overflow-checks = true` 不可关闭。DLL 跑在用户的通达信进程里，内部错误必须被 `catch_unwind` 接住并降级为全零输出，不能让宿主退出，也不能静默输出错位的标记。

CI（`.github/workflows/build.yml`）：push 到 main → fmt / clippy / precheck / debug+release 测试 / 32 位 release 测试 / 性能护栏 → 双位数构建 + DLL 冒烟 → artifact（保留 14 天）；push `v*` 标签 → 同一套流程通过后发布到 Releases。用到的第三方 Action 都固定到 commit SHA（`tools/precheck.py` 第 10 项拦截未固定的写法），升级时 SHA 与注释里的版本号一起改。

## 协议

MIT。算法参考 [YuYuKunKun/chanlun.py](https://github.com/YuYuKunKun/chanlun.py)（MIT）。
