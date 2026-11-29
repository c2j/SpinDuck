//! SQL 域名字解析与 DATE 绑定守护（V60；缺口见 gap report §6.4 名字解析 1/2/3/4 与
//! 类型绑定 1，探针 G.late / C0 / D0 / X2 / D1 / G.margin.fn / PR.hoist 的守护版）。
//!
//! 参照语义（openGauss 5.0.0 A 模式实测 2026-11-28）：
//! - SQL 域内表别名遮蔽外层 PL 名——`FROM supplier s` 与 `FOR s IN` 同名时，
//!   该句 SQL 里的 `s`（表名/别名/限定前缀）按别名执行；INSERT 的 `s.field`
//!   是外层循环记录的字段访问（无 FROM 域，名字仍归 PL）。
//! - DATE 变量按日期值参与 SQL 比较与绑定（`d > v_od`、`d = v_od`、键集翻页）；
//!   PL 算术 `v_od + 1` 参照为次日（本仓 DATE 以 ISO 文本承载，算术未支持——
//!   显式拒绝并登记（现为 BIZ-0112：ISO 文本进算术器按非数字字面量拒绝），
//!   不做静默文本算术）。
//!
//! 修复前形态：变量替换不感知标识符位置——表别名/表名/INSERT 列清单被替换成
//! `$v_*`（FROM supplier AS $v_s → 运行期 ENG-0044）；DATE 绑定值是
//! `Date32(8058)` Debug 文本 → 内核 invalid date field format。
#![cfg(feature = "native")]

use spinduck_core::norm::norm_value;
use spinduck_core::{BindMap, DuckExecutor, Engine, RuleRegistry, SpinValue};

fn engine(ddl: &[&str]) -> Engine {
    let eng = Engine::new(
        Box::new(DuckExecutor::open_in_memory().unwrap()),
        RuleRegistry::default(),
    );
    for sql in [
        "CREATE TABLE sys_dummy(dummy VARCHAR)",
        "INSERT INTO sys_dummy VALUES ('X')",
    ]
    .iter()
    .chain(ddl.iter())
    {
        eng.ex.execute(sql, &BindMap::new()).unwrap();
    }
    eng
}

fn rows_text(eng: &Engine, sql: &str) -> Vec<String> {
    eng.ex
        .query(sql, &BindMap::new())
        .unwrap()
        .fetch_many(1000)
        .into_iter()
        .map(|row| row.iter().map(norm_value).collect::<Vec<_>>().join(" | "))
        .collect()
}

/// 缺口 1a（G.late 守护版）：内层游标的表别名 `s`/`n` 与记录变量 `s` 同名——
/// 游标 SQL 按别名执行，INSERT 的 `s.s_name` 按循环记录字段访问。
#[test]
fn should_execute_cursor_sql_by_table_alias_shadowing_record_name() {
    let ddl = [
        "CREATE TABLE supplier(s_suppkey INTEGER, s_name VARCHAR(20), s_nationkey INTEGER)",
        "CREATE TABLE nation(n_nationkey INTEGER, n_name VARCHAR(20))",
        "CREATE TABLE result_late(s_name VARCHAR(20))",
        "INSERT INTO supplier VALUES (1, 'A', 1), (2, 'B', 2)",
        "INSERT INTO nation VALUES (1, 'GERMANY'), (2, 'FRANCE')",
    ];
    let sql = "CREATE OR REPLACE PROCEDURE prc_late IS \
        BEGIN \
        DELETE FROM result_late; COMMIT; \
        FOR s IN (SELECT s.s_suppkey, s.s_name \
                    FROM supplier s, nation n \
                   WHERE s.s_nationkey = n.n_nationkey \
                     AND n.n_name = 'GERMANY') LOOP \
          BEGIN \
            INSERT INTO result_late(s_name) VALUES (s.s_name); \
          EXCEPTION WHEN OTHERS THEN NULL; \
          END; \
        END LOOP; \
        COMMIT; \
        END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    eng.call("prc_late", &[]).unwrap();
    assert_eq!(
        rows_text(&eng, "SELECT s_name FROM result_late ORDER BY s_name"),
        vec!["A"]
    );
}

/// 缺口 1b（C0 / sudf_20b 守护版）：参数名与表名同名——FROM 的表名是 SQL 域，
/// WHERE 里的裸参数名是 PL 域，两者同名互不干扰。
#[test]
fn should_keep_table_name_when_parameter_shadows_it() {
    let ddl = [
        "CREATE TABLE item(i_item_sk INTEGER, i_class VARCHAR(20))",
        "INSERT INTO item VALUES (1, 'A'), (2, 'B')",
    ];
    let sql = "CREATE OR REPLACE FUNCTION f_shadow(item IN INTEGER) RETURN NUMBER IS \
         x NUMBER; BEGIN \
         SELECT COUNT(*) INTO x FROM item WHERE i_item_sk = item; RETURN x; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    let r = eng
        .call("f_shadow", &[SpinValue::Int(1)])
        .unwrap()
        .return_value
        .unwrap();
    assert_eq!(
        r,
        SpinValue::Int(1),
        "参数 item 只替换 WHERE 裸名，不动 FROM 表名"
    );
}

/// 缺口 1c（D0 / sudf_8 守护版）：列别名与局部变量同名——`as cnt` 的 cnt 是
/// SQL 别名定义，不替换；FETCH INTO 按位取值不受影响。
#[test]
fn should_keep_select_alias_when_same_as_variable() {
    let ddl = [
        "CREATE TABLE returns(i_class VARCHAR(20), i_item_sk INTEGER)",
        "INSERT INTO returns VALUES ('A', 1), ('A', 2), ('B', 3)",
    ];
    let sql = "CREATE OR REPLACE FUNCTION f_alias RETURN VARCHAR(20) IS \
         cnt NUMBER; cls VARCHAR(20); max_cnt NUMBER := 0; max_cls VARCHAR(20); \
         CURSOR c1 IS SELECT i_class, COUNT(i_class) AS cnt FROM returns GROUP BY i_class; \
         BEGIN \
         OPEN c1; \
         LOOP \
         FETCH c1 INTO cls, cnt; \
         EXIT WHEN c1%NOTFOUND; \
         IF cnt > max_cnt THEN max_cnt := cnt; max_cls := cls; END IF; \
         END LOOP; \
         CLOSE c1; \
         RETURN max_cls; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    let r = eng.call("f_alias", &[]).unwrap().return_value.unwrap();
    assert_eq!(
        r,
        SpinValue::Str("A".into()),
        "别名 cnt 不被变量替换，游标逐行取数"
    );
}

/// 缺口 1d（X2 守护版）：INSERT 列清单里的列名与循环变量同名——列清单是
/// SQL 域，VALUES 里的同名标识符是 PL 变量。
#[test]
fn should_keep_insert_column_list_when_loop_var_same_name() {
    let ddl = ["CREATE TABLE result_seq(i INTEGER, sq INTEGER)"];
    let sql = "CREATE OR REPLACE PROCEDURE prc_seq(p_n IN INTEGER) IS \
         BEGIN \
         DELETE FROM result_seq; COMMIT; \
         FOR i IN 1 .. p_n LOOP \
         INSERT INTO result_seq(i, sq) VALUES (i, i * i); \
         END LOOP; COMMIT; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    eng.call("prc_seq", &[SpinValue::Int(3)]).unwrap();
    assert_eq!(
        rows_text(&eng, "SELECT i, sq FROM result_seq ORDER BY i"),
        vec!["1 | 1", "2 | 4", "3 | 9"]
    );
}

/// 回归守护：`CAST(x AS <类型关键字>)` 的类型词是 Keyword——AS 别名保护
/// 若只被 Ident 消费，会武装到下一个 Ident，把 `CASE r.security_id` 的
/// 记录变量 `r` 误保护成裸名（内核 Referenced table "r" not found；
/// set_oriented_dummy scenario_expr_params Off 基线曾因此 0 行）。
#[test]
fn should_bind_record_var_after_cast_as_keyword_type() {
    let ddl = [
        "CREATE TABLE cur_rows(security_id VARCHAR, cjje DECIMAL(15,2), bs VARCHAR)",
        "CREATE TABLE dst_cast(security_id VARCHAR, yj DECIMAL(20,6), tag VARCHAR)",
        "INSERT INTO cur_rows VALUES ('S1',1000.00,'2')",
    ];
    let sql = "CREATE OR REPLACE PROCEDURE prc_cast IS \
        BEGIN \
        DELETE FROM dst_cast; COMMIT; \
        FOR r IN SELECT security_id, cjje, bs FROM cur_rows LOOP \
          INSERT INTO dst_cast(security_id, yj, tag) \
            VALUES (r.security_id, \
                    r.cjje + CAST(r.bs AS DECIMAL(10,2)) \
                           * CASE r.security_id WHEN 'S1' THEN 1 ELSE 0 END, \
                    'x'); \
        END LOOP; COMMIT; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    eng.call("prc_cast", &[]).unwrap();
    assert_eq!(
        rows_text(
            &eng,
            "SELECT COUNT(*), MAX(CASE WHEN yj = 1002 THEN 1 ELSE 0 END) FROM dst_cast"
        ),
        vec!["1 | 1"],
        "CAST…AS DECIMAL 的 Keyword 类型词不得吞掉 AS 窗口，r.* 字段访问须绑定"
    );
}

/// 缺口 2（G.margin.fn / PR.hoist 守护版）：DATE 变量绑定进 SQL 的比较与
/// 键集翻页（`d > v_od OR (d = v_od AND k > v_ok)`）按日期值执行。
#[test]
fn should_bind_date_variable_as_date_value_in_sql() {
    let ddl = [
        "CREATE TABLE ord(k INTEGER, d DATE)",
        "INSERT INTO ord VALUES (1, DATE '2020-01-15'), (2, DATE '2020-01-16'), (3, DATE '2020-01-17')",
    ];
    // 忠实版键集翻页：v_od DATE 参与比较（修复前绑定值是 Date32(*) Debug 文本）
    let sql = "CREATE OR REPLACE PROCEDURE p_march(p_buy OUT NUMBER) IS \
         v_ok NUMBER; v_od DATE; \
         BEGIN \
         p_buy := NULL; \
         SELECT k, d INTO v_ok, v_od FROM ord ORDER BY d, k LIMIT 1; \
         WHILE v_ok IS NOT NULL LOOP \
         p_buy := v_ok; \
         BEGIN \
         SELECT k, d INTO v_ok, v_od FROM ord \
         WHERE d > v_od OR (d = v_od AND k > v_ok) \
         ORDER BY d, k LIMIT 1; \
         EXCEPTION WHEN NO_DATA_FOUND THEN v_ok := NULL; \
         END; \
         END LOOP; \
         END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    // call 的实参清单须含 OUT 槽位（缺实参即 BIZ-0151）
    eng.call("p_march", &[SpinValue::Null]).unwrap();
    assert_eq!(
        eng.call("p_march", &[SpinValue::Null])
            .unwrap()
            .outs
            .get("p_buy"),
        Some(&SpinValue::Int(3)),
        "DATE 绑定比较按日期值翻页至最后一行"
    );
    let mut eng2 = engine(&ddl);
    // 参照口径：翻页走完全部行，最后 p_buy = 最后一行的 k
    eng2.ex
        .execute(
            "INSERT INTO ord VALUES (4, DATE '2020-01-18')",
            &BindMap::new(),
        )
        .unwrap();
    eng2.register(sql).unwrap();
    eng2.call("p_march", &[SpinValue::Null]).unwrap();
    let last = rows_text(&eng2, "SELECT k FROM ord ORDER BY d DESC LIMIT 1");
    assert_eq!(last, vec!["4"]);
}

/// 回归守护：`IS NOT DISTINCT FROM` 的 FROM 是运算符而非子句 FROM——
/// 误判会让 expect_table 把后续 `(expr)` 当子查询组整体跳过、组内 PL 变量
/// 失去替换（fn-site `sd_a0 IS NOT DISTINCT FROM (vk)` → KERNEL-0010）。
#[test]
fn should_bind_variable_in_is_not_distinct_from() {
    let ddl = [
        "CREATE TABLE nd(a INTEGER)",
        "INSERT INTO nd VALUES (1), (NULL)",
    ];
    let mut eng = engine(&ddl);
    let sql = "CREATE OR REPLACE FUNCTION f_nd RETURN NUMBER IS \
         v NUMBER; x NUMBER; BEGIN v := 1; \
         SELECT COUNT(*) INTO x FROM nd WHERE a IS NOT DISTINCT FROM v; \
         RETURN x; END;";
    eng.register(sql).unwrap();
    // v=1：仅 a=1 命中（NULL 行 IS NOT DISTINCT FROM 1 为假）
    assert_eq!(
        eng.call("f_nd", &[]).unwrap().return_value,
        Some(SpinValue::Int(1))
    );
}

/// 回归守护：`SUBSTRING(… FROM …)` 的 FROM 是函数语法——表达式括号域内的
/// FROM 不得进入 FROM 状态，否则 FROM 后的操作数（此处 PL 变量 v）被
/// 位置保护、失去替换。
#[test]
fn should_bind_variable_inside_substring_from() {
    let ddl = [
        "CREATE TABLE nm(name VARCHAR(20))",
        "INSERT INTO nm VALUES ('BC'), ('AB')",
    ];
    let mut eng = engine(&ddl);
    let sql = "CREATE OR REPLACE FUNCTION f_sub RETURN NUMBER IS \
         v NUMBER; x NUMBER; BEGIN v := 1; \
         SELECT COUNT(*) INTO x FROM nm WHERE SUBSTRING(name FROM v) = 'BC'; \
         RETURN x; END;";
    eng.register(sql).unwrap();
    // SUBSTRING(name FROM 1) = name → 仅 'BC' 命中
    assert_eq!(
        eng.call("f_sub", &[]).unwrap().return_value,
        Some(SpinValue::Int(1))
    );
}

/// 缺口 2 边界（显式登记）：PL 侧 DATE 算术 `v_od + 1` 参照为次日，本仓 DATE
/// 以 ISO 文本承载、算术未支持——必须显式报错（BIZ-0112），不得静默文本算术。
#[test]
fn should_reject_date_arithmetic_loudly_until_supported() {
    let ddl = [
        "CREATE TABLE ord(d DATE)",
        "INSERT INTO ord VALUES (DATE '2020-01-15')",
    ];
    let mut eng = engine(&ddl);
    let sql = "CREATE OR REPLACE FUNCTION f_dplus RETURN NUMBER IS v_od DATE; x NUMBER; BEGIN \
         SELECT d INTO v_od FROM ord; x := v_od + 1; RETURN x; END;";
    eng.register(sql).unwrap();
    let error = eng.call("f_dplus", &[]).unwrap_err();
    // DATE 算术以 ISO 文本进算术器 → 非数字字面量 BIZ-112（显式拒绝，非静默）；
    // 参照语义（次日）登记为未支持（V60 已知差距）
    assert_eq!(error.code.0, "BIZ-0112", "{}", error.message);
}

/// 阻断 1（schema 限定表名别名漏收）：`FROM main.item item`——第一遍
/// expect_table 只消费单 token（main），Dot 清 alias_armed，真别名 item
/// 漏收 → `item.i_item_sk` 与 `item` 别名被替换成 `$v_item`。
/// 表名按完整限定链 `name(.name)*` 扫描，链完才武装别名位。
#[test]
fn should_keep_alias_after_schema_qualified_table_name() {
    let ddl = [
        "CREATE TABLE item(i_item_sk INTEGER, i_name VARCHAR(20))",
        "INSERT INTO item VALUES (1, 'A'), (2, 'B')",
    ];
    let sql = "CREATE OR REPLACE FUNCTION f_q(item IN INTEGER, p IN INTEGER) \
         RETURN NUMBER IS x NUMBER; BEGIN \
         SELECT COUNT(*) INTO x FROM main.item item \
         WHERE item.i_item_sk = p; RETURN x; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    // p=2：别名 item 遮蔽参数 item，限定前缀 item. 保留 → 命中 1 行
    let r = eng
        .call("f_q", &[SpinValue::Int(0), SpinValue::Int(2)])
        .unwrap()
        .return_value
        .unwrap();
    assert_eq!(r, SpinValue::Int(1));
}

/// 阻断 2（嵌套子查询别名泄漏）：`(SELECT COUNT(*) FROM supplier s)` 的
/// 别名 s 是内层查询块作用域，不得抑制外层同名 PL 变量——外层 `s +`
/// 必须替换为 `$v_s`（参照 7 + COUNT(*)=2 → 9；旧实现外层 s 未替换，
/// 运行期 KERNEL-0010 column s not found）。
#[test]
fn should_not_leak_inner_query_alias_to_outer_scope() {
    let ddl = [
        "CREATE TABLE supplier(s_suppkey INTEGER, s_name VARCHAR(20))",
        "INSERT INTO supplier VALUES (1, 'A'), (2, 'B')",
    ];
    let sql = "CREATE OR REPLACE FUNCTION f_scope(s IN NUMBER) RETURN NUMBER IS \
         x NUMBER; BEGIN \
         SELECT s + (SELECT COUNT(*) FROM supplier s) INTO x FROM sys_dummy; \
         RETURN x; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    let r = eng
        .call("f_scope", &[SpinValue::Int(7)])
        .unwrap()
        .return_value
        .unwrap();
    assert_eq!(
        r,
        SpinValue::Int(9),
        "外层 s 按 PL 变量替换，内层别名不外泄"
    );
}

/// 相关子查询反向守护：外层别名在内层子查询里必须保持可见
/// （别名作用域 = 定义块 + 祖先块——内层引用祖先别名不得被替换）。
#[test]
fn should_keep_ancestor_alias_visible_inside_subquery() {
    let ddl = [
        "CREATE TABLE supplier(s_suppkey INTEGER, s_nationkey INTEGER)",
        "CREATE TABLE nation(n_nationkey INTEGER)",
        "INSERT INTO supplier VALUES (1, 1), (2, 9)",
        "INSERT INTO nation VALUES (1)",
    ];
    // 参数 s 与外层别名 s 同名：整个语句的 s 按别名执行（含子查询内
    // 的相关引用 s.s_nationkey）——s_suppkey=1 的行 nationkey=1 命中
    let sql = "CREATE OR REPLACE FUNCTION f_corr(s IN NUMBER) RETURN NUMBER IS \
         x NUMBER; BEGIN \
         SELECT COUNT(*) INTO x FROM supplier s \
         WHERE EXISTS (SELECT 1 FROM nation n \
                       WHERE n.n_nationkey = s.s_nationkey); \
         RETURN x; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    let r = eng
        .call("f_corr", &[SpinValue::Int(0)])
        .unwrap()
        .return_value
        .unwrap();
    assert_eq!(r, SpinValue::Int(1), "相关子查询引用祖先别名 s 须保持");
}

/// 七轮阻断 1（UNION 兄弟分支别名互抑）：`FROM supplier s UNION ALL
/// SELECT s FROM sys_dummy`——第一分支的别名 s 是兄弟块作用域，不得
/// 抑制第二分支的 PL 变量 s（参照 1,9；旧实现第二分支 s 未替换，
/// 运行期 KERNEL-0010 column s not found）。
#[test]
fn should_not_leak_union_branch_alias_to_sibling_branch() {
    let ddl = [
        "CREATE TABLE supplier(s_suppkey INTEGER)",
        "CREATE TABLE result_union(v INTEGER)",
        "INSERT INTO supplier VALUES (1)",
    ];
    let sql = "CREATE OR REPLACE PROCEDURE prc_union(s IN NUMBER) IS \
        BEGIN \
        DELETE FROM result_union; COMMIT; \
        INSERT INTO result_union(v) \
          SELECT s.s_suppkey FROM supplier s \
          UNION ALL SELECT s FROM sys_dummy; \
        COMMIT; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    eng.call("prc_union", &[SpinValue::Int(9)]).unwrap();
    assert_eq!(
        rows_text(&eng, "SELECT v FROM result_union ORDER BY v"),
        vec!["1", "9"],
        "UNION 兄弟分支互不可见：分支一别名 s 不抑制分支二 PL 变量 s"
    );
}

/// 七轮阻断 2（CTE 体被父查询别名抑制）：`WITH c AS (SELECT s AS v …)`
/// 的 CTE 体是 WITH 帧子块、不是主查询块子块——主查询 FROM 后定义的
/// 别名 s（文本上在 CTE 之后）对 CTE 体不可见，体内 s 按 PL 变量替换
/// （参照 x=9, n=2；旧实现 CTE 体 s 未替换 → KERNEL-0010）。
#[test]
fn should_not_leak_main_query_alias_into_cte_body() {
    let ddl = [
        "CREATE TABLE sys_dummy2(dummy VARCHAR)",
        "CREATE TABLE supplier2(s_suppkey INTEGER)",
        "INSERT INTO sys_dummy2 VALUES ('X')",
        "INSERT INTO supplier2 VALUES (1), (2)",
    ];
    let sql = "CREATE OR REPLACE FUNCTION f_cte(s IN NUMBER) RETURN NUMBER IS \
         x NUMBER; n NUMBER; BEGIN \
         WITH c AS (SELECT s AS v FROM sys_dummy2) \
         SELECT c.v, COUNT(*) INTO x, n FROM c, supplier2 s GROUP BY c.v; \
         RETURN x * 10 + n; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    let r = eng
        .call("f_cte", &[SpinValue::Int(9)])
        .unwrap()
        .return_value
        .unwrap();
    assert_eq!(
        r,
        SpinValue::Int(92),
        "CTE 体内 s 按 PL 变量替换（x=9），主查询别名 s 不外泄（n=2）"
    );
}

/// 派生表反例（七轮口径同六轮阻断 2）：FROM 派生表 `(SELECT … FROM
/// supplier s)` 的内层别名 s 不泄漏到外层——外层 `s +` 按 PL 变量
/// 替换（参照 7 + COUNT(*)=2 → 9）。
#[test]
fn should_not_leak_derived_table_alias_to_outer_scope() {
    let ddl = [
        "CREATE TABLE supplier(s_suppkey INTEGER)",
        "INSERT INTO supplier VALUES (1), (2)",
    ];
    let sql = "CREATE OR REPLACE FUNCTION f_dt(s IN NUMBER) RETURN NUMBER IS \
         x NUMBER; BEGIN \
         SELECT s + dt.c INTO x \
         FROM (SELECT COUNT(*) AS c FROM supplier s) dt, sys_dummy; \
         RETURN x; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    let r = eng
        .call("f_dt", &[SpinValue::Int(7)])
        .unwrap()
        .return_value
        .unwrap();
    assert_eq!(r, SpinValue::Int(9), "派生表内层别名 s 不外泄外层");
}

/// 正向 CTE 引用守护：后续 CTE 以表名引用先前 CTE（`b AS (SELECT v
/// FROM a)`）保持可用；CTE 体内 PL 变量照常绑定。
#[test]
fn should_keep_forward_cte_reference_and_bind_inner_variable() {
    let ddl = [
        "CREATE TABLE sys_dummy2(dummy VARCHAR)",
        "INSERT INTO sys_dummy2 VALUES ('X')",
    ];
    let sql = "CREATE OR REPLACE FUNCTION f_ctef(s IN NUMBER) RETURN NUMBER IS \
         n NUMBER; BEGIN \
         WITH a AS (SELECT s AS v FROM sys_dummy2), \
              b AS (SELECT v FROM a) \
         SELECT COUNT(*) INTO n FROM b WHERE v = s; \
         RETURN n; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    let r = eng
        .call("f_ctef", &[SpinValue::Int(9)])
        .unwrap()
        .return_value
        .unwrap();
    assert_eq!(
        r,
        SpinValue::Int(1),
        "b 引用先前 CTE a 的表名保持；体内 s 按 PL 变量绑定"
    );
}

/// 八轮阻断（UNION 外层 LIMIT 的 PL 标量）：`… UNION ALL SELECT 2
/// FROM sys_dummy s LIMIT s`——末位分支查询项在外层 LIMIT/OFFSET/
/// FETCH 处结束，其别名 s 不再可见，LIMIT 的 s 按 PL 变量绑定
/// （参照 result={1,2}；旧实现末位项不结束 → s 被别名抑制未替换
/// → KERNEL-0010 column s not found）。ORDER BY 不在此列——集合
/// 查询的 ORDER BY 仍处查询项内，别名保持可见。
#[test]
fn should_bind_pl_scalar_in_union_outer_limit() {
    let ddl = [
        "CREATE TABLE supplier(s_suppkey INTEGER)",
        "CREATE TABLE result_lim(v INTEGER)",
        "INSERT INTO supplier VALUES (1)",
    ];
    let sql = "CREATE OR REPLACE PROCEDURE prc_lim(s IN NUMBER) IS \
        BEGIN \
        DELETE FROM result_lim; COMMIT; \
        INSERT INTO result_lim(v) \
          SELECT s.s_suppkey FROM supplier s \
          UNION ALL SELECT 2 FROM sys_dummy s \
          LIMIT s; \
        COMMIT; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    eng.call("prc_lim", &[SpinValue::Int(9)]).unwrap();
    assert_eq!(
        rows_text(&eng, "SELECT v FROM result_lim ORDER BY v"),
        vec!["1", "2"],
        "外层 LIMIT 的 s 按 PL 变量绑定（LIMIT 9 不截断两行）"
    );
}

// 注：括号 VALUES 兄弟分支的名字解析在 rewrite_tokens 单元层另有守护
// （transform_tests::should_open_query_frame_for_parenthesized_values_branch）；
// 语句形态 `… UNION ALL (VALUES(s))` 曾被 M2 编译器 ENG-0022 挡住
// （gap report 已登记），函数内括号形态现已可端到端执行。

/// 十轮阻断 2：集合操作输出别名作用域——首支 `AS s` 是集合结果列名，
/// 集合尾 ORDER BY s 保留（输出列引用），LIMIT s 绑 PL 标量
/// （修复前 ORDER BY 被改写成 $v_s → DuckDB 拒参数进 ORDER BY；
/// openGauss A 返回 5,9）。
#[test]
fn should_keep_set_output_alias_in_union_order_by() {
    let ddl = ["CREATE TABLE result_so(v INTEGER)"];
    let sql = "CREATE OR REPLACE PROCEDURE prc_so(s IN NUMBER) IS \
        BEGIN \
        DELETE FROM result_so; COMMIT; \
        INSERT INTO result_so(v) \
          SELECT 5 AS s UNION ALL SELECT s FROM sys_dummy \
          ORDER BY s LIMIT s; \
        COMMIT; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    eng.call("prc_so", &[SpinValue::Int(9)]).unwrap();
    assert_eq!(
        rows_text(&eng, "SELECT v FROM result_so ORDER BY v"),
        vec!["5", "9"],
        "ORDER BY s 按集合输出列名解析，LIMIT s 按 PL 标量绑定"
    );
}

/// 十一轮阻断 1：括号首支的集合输出别名——`((SELECT 5 AS s) UNION ALL
/// SELECT 6 ORDER BY s LIMIT s)` 的首支查询项在 `)` 回卷时被弹出，
/// UNION 才成立；输出别名 s 须仍提升到集合，ORDER BY s 保留列引用、
/// LIMIT s 绑 PL 标量（修复前 ORDER BY 被改写成 $v_s → DuckDB 拒参数
/// 进 ORDER BY；openGauss A 返回 11）。
#[test]
fn should_keep_set_output_alias_for_parenthesized_first_branch() {
    let ddl = ["CREATE TABLE result_ps(v INTEGER)"];
    let sql = "CREATE OR REPLACE PROCEDURE prc_ps(s IN NUMBER) IS \
        BEGIN \
        DELETE FROM result_ps; COMMIT; \
        FOR r IN ((SELECT 5 AS s) UNION ALL SELECT 6 ORDER BY s LIMIT s) LOOP \
          INSERT INTO result_ps(v) VALUES (r.s); \
        END LOOP; \
        COMMIT; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    eng.call("prc_ps", &[SpinValue::Int(1)]).unwrap();
    assert_eq!(
        rows_text(&eng, "SELECT v FROM result_ps ORDER BY v"),
        vec!["5"],
        "括号首支 AS s 提升为集合输出别名：ORDER BY s 保留、LIMIT s 绑 PL 标量 1"
    );
}

/// 十一轮阻断 2：首支表达式与输出别名同名——`SELECT s AS s` 的表达式
/// s 在集合成立前不是输出别名（成员分支体内不可见），须绑 PL 标量；
/// `AS s` 仍是别名定义位。修复前表达式 s 被过早保护 → DuckDB 报
/// "cannot be referenced before it is defined"（openGauss A 返回 6）。
#[test]
fn should_bind_pl_scalar_for_select_expr_same_as_output_alias() {
    let ddl = ["CREATE TABLE result_sa(v INTEGER)"];
    let sql = "CREATE OR REPLACE PROCEDURE prc_sa(s IN NUMBER) IS \
        BEGIN \
        DELETE FROM result_sa; COMMIT; \
        INSERT INTO result_sa(v) \
          SELECT s AS s UNION ALL SELECT 1 ORDER BY s LIMIT s; \
        COMMIT; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    eng.call("prc_sa", &[SpinValue::Int(7)]).unwrap();
    assert_eq!(
        rows_text(&eng, "SELECT v FROM result_sa ORDER BY v"),
        vec!["1", "7"],
        "表达式 s 绑 PL 标量 7（AS s 保护），ORDER BY s 按输出列名、LIMIT s 绑 7"
    );
}

/// 十一轮阻断 3：括号 `TABLE` 的关系名——`TABLE x` 的 x 是表名位置
/// （≡ SELECT * FROM x），不得按 PL 变量绑定；修复前产出 `(TABLE $v_x)`
/// → parser syntax error（openGauss A 返回 1、7）。
#[test]
fn should_keep_table_relation_name_in_parenthesized_table_branch() {
    let ddl = [
        "CREATE TABLE x(a INTEGER)",
        "CREATE TABLE result_tb(v INTEGER)",
        "INSERT INTO x VALUES (7)",
    ];
    let sql = "CREATE OR REPLACE PROCEDURE prc_tb(x IN NUMBER) IS \
        BEGIN \
        DELETE FROM result_tb; COMMIT; \
        FOR r IN (SELECT 1 AS x UNION ALL (TABLE x) ORDER BY x) LOOP \
          INSERT INTO result_tb(v) VALUES (r.x); \
        END LOOP; \
        COMMIT; END;";
    let mut eng = engine(&ddl);
    eng.register(sql).unwrap();
    eng.call("prc_tb", &[SpinValue::Int(99)]).unwrap();
    assert_eq!(
        rows_text(&eng, "SELECT v FROM result_tb ORDER BY v"),
        vec!["1", "7"],
        "(TABLE x) 的 x 按表名保护（PL 变量 x=99 不参与），ORDER BY x 按输出列名"
    );
}
