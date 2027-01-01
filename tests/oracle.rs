//! 大样本笔端点 oracle：tests/fixtures/oracle_strokes.json 由 tools/gen_oracle_fixture.py
//! 运行 chan.py 参考实现生成（2 万根级序列 + 手写边界序列），行情由 tests/common/oracle.rs
//! 的整数发生器逐位复现。
//!
//! 旧的近似实现在三份 parity 夹具（600~800 根）上全对，却与本夹具 35 例中的 18 例不同
//! （300 根的随机序列也有约四成不同，不只是超长序列）——流式 `笔.分析` 的正确性必须由
//! 参考实现的输出钉住，parity 夹具钉不住。

mod common;

use chanlun_tdx::chan::{build_strokes, build_strokes_with_limit, merge_and_mark};
use serde_json::Value;

fn load() -> Vec<Value> {
    let path = std::env::var("ORACLE_FIXTURE").unwrap_or_else(|_| {
        format!(
            "{}/tests/fixtures/oracle_strokes.json",
            env!("CARGO_MANIFEST_DIR")
        )
    });
    let doc: Value = serde_json::from_str(
        &std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}")),
    )
    .unwrap();
    doc["cases"].as_array().unwrap().clone()
}

#[test]
fn strokes_match_chanpy_oracle() {
    let cases = load();
    let (mut bad, mut total) = (Vec::new(), 0usize);
    for c in &cases {
        let r = common::oracle::check_case(c);
        if r.ok {
            total += r.bis;
        } else {
            bad.push(format!("{}: {}", r.name, r.detail));
        }
    }
    assert!(
        bad.is_empty(),
        "与 chan.py 笔端点不一致 {}/{} 例:\n{}",
        bad.len(),
        cases.len(),
        bad.join("\n")
    );
    // 2 万根级序列必须真的长出大量笔，否则夹具失去区分力
    assert!(cases.len() >= 20, "夹具用例过少: {}", cases.len());
    assert!(total > 5000, "夹具笔数过少: {total}");
}

/// 分析任务数护栏：超限必须返回 None（由 [`build_strokes`] panic → `catch_unwind` 兜底），
/// 而不是像旧实现那样 `break` 返回被截断的笔；限额充足时结果与不限额一致。
#[test]
fn task_limit_is_enforced() {
    let bars = common::oracle::ticks_to_bars(&common::oracle::oracle_ticks(303, 3000));
    let ks = merge_and_mark(&bars);
    assert_eq!(build_strokes_with_limit(&bars, &ks, 0), None);
    assert_eq!(build_strokes_with_limit(&bars, &ks, 16), None);
    let full = build_strokes(&bars, &ks);
    assert!(!full.is_empty());
    assert_eq!(
        build_strokes_with_limit(&bars, &ks, bars.len() * 8),
        Some(full)
    );
}

/// 回归：旧实现（「跳右」写成 jump(f.k+2)）在这个种子上撞 200 万次迭代上限——2 万根只剩
/// 106 笔（chan.py 为 638 笔），单次耗时 1 秒以上。新实现必须在任务护栏内完成且与 chan.py 一致。
#[test]
fn old_truncation_seed_matches_chanpy() {
    let case = load()
        .into_iter()
        .find(|c| c["name"] == "large_s1960479911")
        .expect("夹具缺少活锁回归用例 large_s1960479911");
    let r = common::oracle::check_case(&case);
    assert!(r.ok, "{}", r.detail);

    let bars = common::oracle::ticks_to_bars(&common::oracle::oracle_ticks(
        case["seed"].as_u64().unwrap(),
        case["n"].as_u64().unwrap() as usize,
    ));
    let ks = merge_and_mark(&bars);
    // 实测每根K线约 2 个分析任务；8/根 仍远低于 build_strokes 的护栏（256/根）
    assert_eq!(
        build_strokes_with_limit(&bars, &ks, bars.len() * 8),
        Some(build_strokes(&bars, &ks))
    );
}
