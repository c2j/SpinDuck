//! SpinDuck 存储过程兼容能力验证与回归套件（数据驱动，7 大维度 120 条真实案例）。
//!
//! 案例夹具按维度存放在 `spinduck/tests/fixtures/proc_compat/d1..d7_*.toml`，
//! 溯源至 `openGauss-server` 官方回归（`.sql` + `.out`）与本机真实 GaussDB 存过仓库。
//!
//! 6 类分级：`PASS` / `REJECTED_EXPECTED` / `PARSE_FAIL` / `COMPILE_GAP` / `RUNTIME_ERROR`
//! / `SEMANTIC_MISMATCH`（P0 静默语义偏差，须标 `known_semantic_mismatch = true` 锁定现状）。
//! 探针模式：`COMPAT_PROBE=1 cargo test --features cli --test proc_compat_corpus -- --nocapture`

#![cfg(feature = "native")]

use serde::Deserialize;
use spinduck_core::engine::Engine;
use spinduck_core::error::{EngineError, FaultDomain};
use spinduck_core::exec::{BindMap, SqlExecutor};
use spinduck_core::ir::set_oriented::SetOrientedMode;
use spinduck_core::norm::{norm, norm_scalar, norm_value};
use spinduck_core::rules::RuleRegistry;
use spinduck_core::sql::DuckExecutor;
use spinduck_core::value::SpinValue;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const FIXTURE_FILES: &[&str] = &[
    "d1_params_call.toml",
    "d2_vars_types.toml",
    "d3_control_loops.toml",
    "d4_cursors_dynamic.toml",
    "d5_exceptions_tx.toml",
    "d6_dml_builtins.toml",
    "d7_packages_batch.toml",
];

#[derive(Debug, Deserialize)]
struct SuiteFile {
    case: Vec<CompatCase>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Disposition {
    Pass,
    RejectedExpected,
    ParseFail,
    CompileGap,
    RuntimeError,
    SemanticMismatch,
}

#[derive(Debug, Deserialize)]
struct CompatCase {
    id: String,
    title: String,
    dimension: String,
    source_group: String,
    source_ref: String,
    #[serde(default)]
    setup_sql: Vec<String>,
    routines: Vec<String>,
    call_routine: String,
    #[serde(default)]
    call_args: Vec<String>,
    #[serde(default)]
    check_batch_atomic: bool,
    disposition: Disposition,
    #[serde(default)]
    expected_return: Option<String>,
    #[serde(default)]
    expected_outs: BTreeMap<String, String>,
    #[serde(default)]
    verify_sql: Option<String>,
    #[serde(default)]
    expected_rows: Option<String>,
    #[serde(default)]
    expected_stage: Option<String>,
    #[serde(default)]
    expected_domain: Option<String>,
    #[serde(default)]
    expected_code: Option<String>,
    #[serde(default)]
    expected_msg_contains: Option<String>,
    #[serde(default)]
    known_semantic_mismatch: bool,
    #[serde(default)]
    oracle_expected: Option<String>,
    #[serde(default)]
    actual_return: Option<String>,
    #[serde(default)]
    actual_outs: BTreeMap<String, String>,
    #[serde(default)]
    actual_rows: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct RunSuccess {
    ret: String,
    outs: BTreeMap<String, String>,
    rows: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct RunFailure {
    stage: &'static str,
    domain: &'static str,
    code: String,
    message: String,
    rows_after: Option<String>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proc_compat")
}

fn load_suite(file: &str) -> Vec<CompatCase> {
    let path = fixtures_dir().join(file);
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("读取夹具 {} 失败: {e}", path.display()));
    toml::from_str::<SuiteFile>(&raw)
        .unwrap_or_else(|e| panic!("解析夹具 {} 失败: {e}", path.display()))
        .case
}

fn parse_arg(lit: &str) -> SpinValue {
    let t = lit.trim();
    if t.eq_ignore_ascii_case("null") {
        SpinValue::Null
    } else if t.eq_ignore_ascii_case("true") {
        SpinValue::Bool(true)
    } else if t.eq_ignore_ascii_case("false") {
        SpinValue::Bool(false)
    } else if let Some(s) = t.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')) {
        SpinValue::Str(s.replace("''", "'"))
    } else if let Ok(i) = t.parse::<i64>() {
        SpinValue::Int(i)
    } else {
        SpinValue::Str(t.to_string())
    }
}

fn to_failure(stage: &'static str, e: EngineError) -> RunFailure {
    let domain = match e.domain {
        FaultDomain::Engine => "ENGINE",
        FaultDomain::Kernel => "KERNEL",
        FaultDomain::Business => "BUSINESS",
        FaultDomain::Env => "ENV",
    };
    RunFailure {
        stage,
        domain,
        code: e.code.to_string(),
        message: e.message,
        rows_after: None,
    }
}

fn query_rows(eng: &Engine, sql: &str) -> Result<String, RunFailure> {
    let mut rs = eng
        .ex
        .query(sql, &BindMap::new())
        .map_err(|e| to_failure("verify", e))?;
    let rows = rs.fetch_many(1000);
    Ok(rows
        .iter()
        .map(|r| r.iter().map(norm_value).collect::<Vec<_>>().join("|"))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn run_once(c: &CompatCase, mode: SetOrientedMode) -> Result<RunSuccess, RunFailure> {
    let ex = DuckExecutor::open_in_memory().expect("open duckdb");
    for stmt in &c.setup_sql {
        ex.execute(stmt, &BindMap::new())
            .unwrap_or_else(|e| panic!("[{}] setup_sql 失败: {e}\n{stmt}", c.id));
    }
    let mut eng = Engine::new(Box::new(ex), RuleRegistry::default());
    eng.set_oriented = mode;
    for r in &c.routines {
        eng.register(r).map_err(|e| to_failure("register", e))?;
    }
    let args: Vec<SpinValue> = c.call_args.iter().map(|a| parse_arg(a)).collect();
    let res = match eng.call(&c.call_routine, &args) {
        Ok(r) => r,
        Err(e) => {
            let mut f = to_failure("call", e);
            if let Some(sql) = &c.verify_sql {
                f.rows_after = query_rows(&eng, sql).ok();
            }
            return Err(f);
        }
    };
    let outs = res
        .outs
        .into_iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), norm_value(&v)))
        .collect();
    let rows = c
        .verify_sql
        .as_deref()
        .map(|s| query_rows(&eng, s))
        .transpose()?;
    Ok(RunSuccess {
        ret: norm_scalar(res.return_value),
        outs,
        rows,
    })
}

fn check_success(
    id: &str,
    tag: &str,
    got: &RunSuccess,
    w_ret: &Option<String>,
    w_outs: &BTreeMap<String, String>,
    w_rows: &Option<String>,
    bad: &mut Vec<String>,
) {
    if let Some(wr) = w_ret {
        let wn = norm(Some(wr.clone()));
        if got.ret != wn {
            bad.push(format!(
                "[{id}/{tag}] return 期望 {wn:?}，实际 {:?}",
                got.ret
            ));
        }
    }
    for (k, wv) in w_outs {
        let (key, wn) = (k.to_ascii_lowercase(), norm(Some(wv.clone())));
        if got.outs.get(&key) != Some(&wn) {
            bad.push(format!(
                "[{id}/{tag}] OUT {key} 期望 {wn:?}，实际 {:?}",
                got.outs.get(&key)
            ));
        }
    }
    if let Some(wr) = w_rows {
        let actual = got.rows.as_deref().unwrap_or("");
        if actual != wr.as_str() {
            bad.push(format!("[{id}/{tag}] rows 期望:\n{wr}\n实际:\n{actual}"));
        }
    }
}

fn check_failure(id: &str, tag: &str, got: &RunFailure, c: &CompatCase, bad: &mut Vec<String>) {
    if c.expected_stage.as_deref().is_some_and(|s| got.stage != s) {
        bad.push(format!(
            "[{id}/{tag}] stage 期望 {:?}，实际 {}",
            c.expected_stage, got.stage
        ));
    }
    if c.expected_domain
        .as_deref()
        .is_some_and(|d| got.domain != d)
    {
        bad.push(format!(
            "[{id}/{tag}] domain 期望 {:?}，实际 {}",
            c.expected_domain, got.domain
        ));
    }
    if c.expected_code.as_deref().is_some_and(|cd| got.code != cd) {
        bad.push(format!(
            "[{id}/{tag}] code 期望 {:?}，实际 {} ({})",
            c.expected_code, got.code, got.message
        ));
    }
    if let Some(frag) = &c.expected_msg_contains {
        if !got.message.contains(frag) {
            bad.push(format!(
                "[{id}/{tag}] msg 缺少 {frag:?}，实际 {:?}",
                got.message
            ));
        }
    }
    if let Some(wr) = &c.expected_rows {
        let actual = got.rows_after.as_deref().unwrap_or("");
        if actual != wr.as_str() {
            bad.push(format!(
                "[{id}/{tag}] 错误后 rows 期望:\n{wr}\n实际:\n{actual}"
            ));
        }
    }
}

fn verify_case(c: &CompatCase, bad: &mut Vec<String>) {
    let off = run_once(c, SetOrientedMode::Off);
    let strict = run_once(c, SetOrientedMode::Strict);
    let batch = c
        .check_batch_atomic
        .then(|| run_once(c, SetOrientedMode::BatchAtomic));
    if std::env::var("COMPAT_PROBE").is_ok() {
        println!(
            "PROBE {} [{}|{}] off={off:?} strict_eq={} batch_eq={}",
            c.id,
            c.dimension,
            c.source_group,
            strict == off,
            batch.as_ref().is_none_or(|b| *b == off)
        );
        return;
    }
    match c.disposition {
        Disposition::Pass => {
            if c.expected_code.is_some() {
                match &off {
                    Err(f) => check_failure(&c.id, "off", f, c, bad),
                    Ok(ok) => bad.push(format!("[{}] 期望业务异常，实际成功: {ok:?}", c.id)),
                }
            } else {
                match &off {
                    Ok(ok) => check_success(
                        &c.id,
                        "off",
                        ok,
                        &c.expected_return,
                        &c.expected_outs,
                        &c.expected_rows,
                        bad,
                    ),
                    Err(f) => bad.push(format!("[{}] 期望 PASS，实际失败: {f:?}", c.id)),
                }
            }
            if strict != off {
                bad.push(format!("[{}] Strict != Off: {strict:?} vs {off:?}", c.id));
            }
            if let Some(b) = &batch {
                if b != &off {
                    bad.push(format!("[{}] BatchAtomic != Off: {b:?} vs {off:?}", c.id));
                }
            }
        }
        Disposition::RejectedExpected
        | Disposition::ParseFail
        | Disposition::CompileGap
        | Disposition::RuntimeError => match &off {
            Err(f) => {
                check_failure(&c.id, "off", f, c, bad);
                if f.stage == "call" && strict != off {
                    bad.push(format!(
                        "[{}] Strict != Off on error: {strict:?} vs {off:?}",
                        c.id
                    ));
                }
            }
            Ok(ok) => bad.push(format!(
                "[{}] 期望 {:?}，实际静默成功: {ok:?}",
                c.id, c.disposition
            )),
        },
        Disposition::SemanticMismatch => {
            if !c.known_semantic_mismatch || c.oracle_expected.as_deref().unwrap_or("").is_empty() {
                bad.push(format!(
                    "[{}] SEMANTIC_MISMATCH 缺少 known_semantic_mismatch/oracle_expected",
                    c.id
                ));
                return;
            }
            match &off {
                Ok(ok) => check_success(
                    &c.id,
                    "known_semantic_mismatch",
                    ok,
                    &c.actual_return,
                    &c.actual_outs,
                    &c.actual_rows,
                    bad,
                ),
                Err(f) => bad.push(format!(
                    "[{}] known_semantic_mismatch 现已报错（请重评级别）: {f:?}",
                    c.id
                )),
            }
        }
    }
}

fn run_suite_file(file: &str) {
    let cases = load_suite(file);
    assert!(!cases.is_empty(), "{file} 不得为空");
    let mut bad = Vec::new();
    for c in &cases {
        let _ = (&c.title, &c.source_ref, &c.note);
        verify_case(c, &mut bad);
    }
    assert!(
        bad.is_empty(),
        "[{file}] 失败（{} 条）：\n{}",
        bad.len(),
        bad.join("\n")
    );
}

#[test]
fn compat_d1_params_call() {
    run_suite_file("d1_params_call.toml");
}
#[test]
fn compat_d2_vars_types() {
    run_suite_file("d2_vars_types.toml");
}
#[test]
fn compat_d3_control_loops() {
    run_suite_file("d3_control_loops.toml");
}
#[test]
fn compat_d4_cursors_dynamic() {
    run_suite_file("d4_cursors_dynamic.toml");
}
#[test]
fn compat_d5_exceptions_tx() {
    run_suite_file("d5_exceptions_tx.toml");
}
#[test]
fn compat_d6_dml_builtins() {
    run_suite_file("d6_dml_builtins.toml");
}
#[test]
fn compat_d7_packages_batch() {
    run_suite_file("d7_packages_batch.toml");
}

#[test]
fn compat_corpus_integrity() {
    let (mut ids, mut dims, mut groups) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for file in FIXTURE_FILES {
        for c in load_suite(file) {
            assert!(ids.insert(c.id.clone()), "重复案例 ID: {}", c.id);
            assert!(
                !c.source_ref.trim().is_empty(),
                "[{}] 缺少 source_ref",
                c.id
            );
            dims.insert(c.dimension);
            groups.insert(c.source_group);
            if c.disposition == Disposition::SemanticMismatch {
                assert!(
                    c.known_semantic_mismatch,
                    "[{}] 须标 known_semantic_mismatch=true",
                    c.id
                );
            }
        }
    }
    assert!(
        ids.len() >= 100,
        "回归语料总量须 >= 100，当前 {}",
        ids.len()
    );
    assert_eq!(dims.len(), 7, "须覆盖全部 7 大维度，当前 {:?}", dims);
    assert!(groups.contains("opengauss_server") && groups.contains("local_gauss"));
}
