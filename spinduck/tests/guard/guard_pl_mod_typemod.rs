//! `%` 操作数 typemod 合法性守护（illegal type modifier → BIZ-0136）。
//!
//! 从 guard_pl_mod_reject.rs 拆出（AGENTS §3 规模限制）：覆盖
//! `::type(p…)` 参数组在 MOD 操作数区间的 openGauss 口径判定——
//! 不收参数组的类型族带参、重复参数组毒化、越界参数显式拒绝；
//! DECIMAL/FLOAT/字符族/时间族合法参数组放行。
#![cfg(feature = "native")]

use spinduck_core::{BindMap, DuckExecutor, Engine, RuleRegistry, SpinValue, SqlExecutor};

fn engine() -> Engine {
    let eng = Engine::new(
        Box::new(DuckExecutor::open_in_memory().unwrap()),
        RuleRegistry::default(),
    );
    eng.ex
        .execute("CREATE TABLE sys_dummy(dummy VARCHAR)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO sys_dummy VALUES ('X')", &BindMap::new())
        .unwrap();
    eng
}

#[test]
fn should_reject_aggregate_operand_with_illegal_typemod_divisor() {
    // 九轮复审③：非法 typemod（openGauss 全部报错的形态）不得被
    // cast 后零性分类"救活"——unsafe + Other → BIZ-0136 显式拒绝，
    // 不让 Zero/NonZero 分类丢弃或放行会掩盖内核类型错误的除数。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE ctm(x BIGINT)",
        "INSERT INTO ctm VALUES (1),(2),(3)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    // 注：`DOUBLE PRECISION(10)`/`REAL(10)` 形态在 ogsql-parser 即有损
    // 丢弃参数组（parse error + formatter 输出无参形态），改写层不可达——
    // 上游限制已登记 validation.md；此处用参数组可幸存到文本层的
    // `FLOAT(0)`（p∉1..=53，openGauss 报错）钉住同一判定。
    for (fname, expr) in [
        ("f_tm1", "0.4::DECIMAL(0,0)"),
        ("f_tm2", "1::BIGINT(10)"),
        ("f_tm3", "0.4::FLOAT(0)"),
    ] {
        let sql = format!(
            "CREATE OR REPLACE FUNCTION {fname} RETURN NUMBER IS \
             v NUMBER; BEGIN SELECT COUNT(*) % {expr} INTO v FROM ctm; RETURN v; END;"
        );
        let error = eng.register(&sql).unwrap_err();
        assert_eq!(error.code.0, "BIZ-0136", "{expr} => {}", error.message);
    }
}

#[test]
fn should_reject_illegal_typemod_on_safe_percent_operands() {
    // 十一轮复审①：BIGINT/INT 不收 typemod（openGauss 语法错误）。
    // 安全操作数不经 literal_class——旧实现原样进绑定形态，DuckDB 对
    // typemod 不校验 → 静默"注册成功"与参照分歧；operand_of typemod
    // 总检 → BIZ-0136。SELECT INTO 通道 formatter 保留 `::BIGINT(10)`。
    let mut eng = engine();
    for (fname, expr) in [("f_ti1", "1::BIGINT(10)"), ("f_ti2", "1::INT(4)")] {
        let sql = format!(
            "CREATE OR REPLACE FUNCTION {fname} RETURN NUMBER IS \
             v NUMBER; BEGIN SELECT 7 % {expr} INTO v FROM sys_dummy; \
             RETURN v; END;"
        );
        let error = eng.register(&sql).unwrap_err();
        assert_eq!(error.code.0, "BIZ-0136", "{expr} => {}", error.message);
    }
}

#[test]
fn should_reject_illegal_typemod_in_dynamic_sql_channel() {
    // 十一轮复审②③：动态 SQL 字符串原文直达 rewrite_sql 全管线。
    // 分层拒绝口径：
    // - 语法级非法（`::DOUBLE PRECISION(10)` 参数组、`T(p)(q)` 重复组）
    //   ogsql 解析失败 → BIZ-0061 显式拒绝（不静默接受）；
    // - 语法合法但 openGauss 非法（`::BIGINT(10)` 整型族不收 typemod）
    //   解析通过 → operand_of typemod 总检 → BIZ-0136。
    // （静态 PL 通道的同款形态被 PL 解析截断 sql_text——上游有损
    // 解析，登记 validation.md。）
    let mut eng = engine();
    eng.ex
        .execute("CREATE TABLE cdup(x BIGINT)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO cdup VALUES (1),(2),(3)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("CREATE TABLE out_ti(v BIGINT)", &BindMap::new())
        .unwrap();
    for (pname, dyn_sql, want) in [
        (
            "p_dyn1",
            "INSERT INTO out_ti SELECT 7 % 1::DOUBLE PRECISION(10) FROM sys_dummy",
            "BIZ-0061",
        ),
        (
            "p_dyn2",
            "INSERT INTO out_ti SELECT COUNT(*) % 0.4::DECIMAL(3, 1)(3, 1) FROM cdup",
            "BIZ-0061",
        ),
        (
            "p_dyn3",
            "INSERT INTO out_ti SELECT 7 % 1::BIGINT(10) FROM sys_dummy",
            "BIZ-0136",
        ),
    ] {
        let sql = format!(
            "CREATE PROCEDURE {pname} IS BEGIN \
             EXECUTE IMMEDIATE '{dyn_sql}'; END;"
        );
        eng.register(&sql).unwrap();
        let error = eng.call(pname, &[]).unwrap_err();
        assert_eq!(error.code.0, want, "{dyn_sql} => {}", error.message);
    }
}

#[test]
fn should_fold_legal_decimal_typemod_zero_divisor_like_gaussdb() {
    // 十二轮矩阵⑦回归守护：`0.04::DECIMAL(3, 1)` 合法 typemod、cast 后
    // 值 0.0（scale=1 四舍五入）→ MOD(n,0)=n 返回被除数（参照 9）。
    // 覆盖安全路径（绑定形态 CASE）、unsafe 路径（literal_class→Zero
    // 退化）、mod() 函数形式与窗口规约 spec 四格。
    let mut eng = engine();
    for sql in [
        "CREATE TABLE cdtm(x BIGINT)",
        "INSERT INTO cdtm VALUES (1),(2),(3)",
        "CREATE TABLE out_dtm(a BIGINT, b BIGINT)",
    ] {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    for (fname, expr, from, want) in [
        ("f_dt1", "9 % 0.04::DECIMAL(3, 1)", "sys_dummy", "dec9"),
        ("f_dt2", "mod(9, 0.04::DECIMAL(3,1))", "sys_dummy", "dec9"),
        ("f_dt3", "COUNT(*) % 0.04::DECIMAL(3, 1)", "cdtm", "int3"),
    ] {
        let sql = format!(
            "CREATE OR REPLACE FUNCTION {fname} RETURN NUMBER IS \
             v NUMBER; BEGIN SELECT {expr} INTO v FROM {from}; RETURN v; END;"
        );
        eng.register(&sql).unwrap();
        let got = eng.call(fname, &[]).unwrap().return_value;
        match want {
            "dec9" => assert_eq!(got, Some(SpinValue::Decimal(90, 38, 1)), "{expr}"),
            _ => assert_eq!(got, Some(SpinValue::Int(3)), "{expr}"),
        }
    }
    // 窗口规约 spec 同口径：除数折叠为 0 → ORDER BY 键 = x 本身
    // （累计和 1,3,6，参照同 `0.4::INTEGER` 形态）。
    let sql = "CREATE PROCEDURE p_dtm IS BEGIN \
        FOR r IN SELECT x, SUM(x) OVER (ORDER BY x % 0.04::DECIMAL(3, 1)) AS m \
        FROM cdtm ORDER BY x LOOP \
        INSERT INTO out_dtm VALUES (r.x, r.m); END LOOP; END;";
    eng.register(sql).unwrap();
    eng.call("p_dtm", &[]).unwrap();
    let got = eng
        .ex
        .query("SELECT a, b FROM out_dtm ORDER BY a", &BindMap::new())
        .unwrap()
        .fetch_many(10);
    assert_eq!(
        got,
        vec![
            vec![SpinValue::Int(1), SpinValue::Int(1)],
            vec![SpinValue::Int(2), SpinValue::Int(3)],
            vec![SpinValue::Int(3), SpinValue::Int(6)],
        ]
    );
}

#[test]
fn should_reject_double_precision_typemod_in_select_into_channel() {
    // 十三轮复审①：`::DOUBLE PRECISION(10)`——多词类型+参数组组合。
    // SELECT INTO 通道经 formatter 有损重建（参数组在上游即被丢弃），
    // 改写层 operand_of 不可达 → 原文侧 typemod 总检 → BIZ-0136
    // （openGauss：语法错误；此前实测注册成功、调用静默 NULL）。
    let mut eng = engine();
    let sql = "CREATE OR REPLACE FUNCTION f_r13dp RETURN NUMBER IS \
              v NUMBER; BEGIN SELECT 7 % 1::DOUBLE PRECISION(10) INTO v \
              FROM sys_dummy; RETURN v; END;";
    let error = eng.register(sql).unwrap_err();
    assert_eq!(error.code.0, "BIZ-0136", "{}", error.message);
}

#[test]
fn should_reject_duplicate_type_params_in_select_into_channel() {
    // 十三轮复审②：`::DECIMAL(3,1)(3,1)` 重复参数组——毒化空 vec 须在
    // unsafe 分支（COUNT(*) 聚合操作数）同样生效。SELECT INTO 通道
    // formatter 丢弃第二组 → 原文侧总检 → BIZ-0136。
    let mut eng = engine();
    eng.ex
        .execute("CREATE TABLE cdup(x BIGINT)", &BindMap::new())
        .unwrap();
    eng.ex
        .execute("INSERT INTO cdup VALUES (1),(2),(3)", &BindMap::new())
        .unwrap();
    let sql = "CREATE OR REPLACE FUNCTION f_r13dup RETURN NUMBER IS \
              v NUMBER; BEGIN SELECT COUNT(*) % 0.4::DECIMAL(3, 1)(3, 1) \
              INTO v FROM cdup; RETURN v; END;";
    let error = eng.register(sql).unwrap_err();
    assert_eq!(error.code.0, "BIZ-0136", "{}", error.message);
}

#[test]
fn scratch_duck_semantics() {
    use spinduck_core::{BindMap, DuckExecutor};
    let ex = DuckExecutor::open_in_memory().unwrap();
    for sql in [
        "SELECT 3 % 0.4::DOUBLE PRECISION AS v",
        "SELECT 3 % 1.5::DOUBLE PRECISION AS v",
        "SELECT 3 % 2.5::DOUBLE PRECISION AS v",
        "SELECT 1.5::DOUBLE PRECISION % 3 AS v",
        "SELECT 1.5::DOUBLE PRECISION::BIGINT AS v",
        "SELECT 2.5::DOUBLE PRECISION::BIGINT AS v",
        "SELECT -2.5::DOUBLE PRECISION::BIGINT AS v",
        "SELECT round(2.5::DOUBLE) AS v",
        "SELECT round(3.5::DOUBLE) AS v",
        "SELECT round(-2.5::DOUBLE) AS v",
        "SELECT typeof(3) AS v",
        "SELECT typeof(3::BIGINT) AS v",
        "SELECT typeof(1.5) AS v",
        "SELECT typeof(1.5::DOUBLE PRECISION) AS v",
        "SELECT 5.5 % 1.5::DOUBLE PRECISION AS v",
        "SELECT 5.5::NUMERIC % 1.5::DOUBLE PRECISION AS v",
        "SELECT -5.5::NUMERIC % 1.5::DOUBLE PRECISION AS v",
        "SELECT 3 % 1e19::DOUBLE PRECISION AS v",
    ] {
        let r = ex.query(sql, &BindMap::new());
        match r {
            Ok(mut s) => eprintln!("VAL {sql} => {:?}", s.fetch_many(1)),
            Err(e) => eprintln!("ERR {sql} => {}", e.message.lines().next().unwrap_or("")),
        }
    }
}
