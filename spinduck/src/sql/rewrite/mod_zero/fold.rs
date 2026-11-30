//! `%`/`mod()` 零模守卫的 fold 机制：操作数链 → 嵌套绑定/内联分流。
//! 从 mod_zero.rs 拆出（AGENTS §3 规模限制）。
//!
//! 每层用标量子查询把操作数绑定到派生表列：`acc`/`b` 各出现一次，
//! CASE 只引用别名——易变操作数（nextval/random/UDF）只求值一次，
//! 链式输出规模线性。unsafe（聚合/窗口/子查询）操作数不能进派生表，
//! 按除数可证明性分流；浮点族字面量除数按 acc 类型族走 openGauss
//! int8 解析或原生 fmod（十四轮③）。

use crate::error::EngineError;

use super::{
    aggregate_family, float_lit_plan, has_float_cast, literal_class, literal_family, FloatLitPlan,
    LitClass, Operand, OperandFamily,
};

/// `(a % b % c)` 左结合折成嵌套零模守卫（产物不含 `mod(`，见模块头注释）。
///
/// 每层用标量子查询把操作数绑定到派生表列：`acc`/`b` 各出现一次，
/// CASE 只引用别名——易变操作数（nextval/random/UDF）只求值一次，
/// 链式输出规模线性（旧实现文本双份复制 → 2^k 膨胀 + 副作用双求值，
/// 三轮复审阻断 2）。语义与 `CASE WHEN b = 0 THEN a ELSE a % b END` 等价：
/// `_b` 为 NULL 时条件非真走 ELSE，`_a % _b` 得 NULL，NULL 传播不变。
///
/// 聚合/窗口/子查询操作数（unsafe_ctx）不能进派生表（V61 三轮复审阻断）：
/// 按除数可证明性分流——字面量 0 退化为被除数、非零数值/NULL 字面量走
/// 内核原生 `%`、其余显式 BIZ-0136。unsafe 一旦出现，acc 侧保持 unsafe
/// （绑定产物内嵌该操作数）。
/// `via_mod_call`：本 fold 源自 `mod(a,b)` 函数——openGauss `mod()` 恒走
/// 数值口径，浮点族字面量**不做** int8 解析（十四轮③）。
pub(super) fn fold(
    operands: &[Operand],
    spec: bool,
    via_mod_call: bool,
) -> Result<String, EngineError> {
    if spec {
        return fold_in_spec(operands, via_mod_call);
    }
    let (mut acc, mut acc_fam) = first_operand(operands, via_mod_call);
    // 十七轮③：首操作数 rint 溢出/下溢的字面量只在**整数族对侧**才触发
    // openGauss int8 范围错误——`1e300::DP % 3` 参照 ERROR；两侧均浮点
    // 保留数值 fmod（`1e300::DP % 1.5::DP` 走原生路径）。Underflow
    // 字面量本身在参照侧 cast 即报错，与对侧族无关 → 恒拒。
    if !via_mod_call && operands.len() > 1 {
        match float_lit_plan(&operands[0].text) {
            FloatLitPlan::Underflow => {
                return Err(EngineError::business(
                    136,
                    "MOD zero-guard: float operand out of int8 range",
                ));
            }
            FloatLitPlan::Overflow if literal_family(&operands[1].text) == OperandFamily::Int => {
                return Err(EngineError::business(
                    136,
                    "MOD zero-guard: float operand out of int8 range",
                ));
            }
            _ => {}
        }
    }
    let mut acc_unsafe = operands[0].unsafe_ctx;
    for op in &operands[1..] {
        let plan = float_plan_of(&op.text, via_mod_call);
        let (text, fam) = if acc_unsafe || op.unsafe_ctx {
            unsafe_step(&acc, acc_fam, op, plan)?
        } else {
            safe_step(&acc, acc_fam, op, plan, via_mod_call)?
        };
        acc = text;
        acc_fam = fam;
        acc_unsafe |= op.unsafe_ctx;
    }
    Ok(acc)
}

/// 首个操作数的（文本, 类型族）：`float-literal % int-family` 对称形态
/// 同样按 openGauss int8 解析——被除数浮点字面量经 rint 折成整数
/// （`1.5::DP % 3` = `2 % 3` = 2）。仅当下一操作数族可证 Int 时替换，
/// 否则保留原文走原生路径（族不可证时无法判定 openGauss 走哪族）。
fn first_operand(operands: &[Operand], via_mod_call: bool) -> (String, OperandFamily) {
    let first = &operands[0];
    if !via_mod_call && operands.len() > 1 {
        if let (FloatLitPlan::Rint(r), OperandFamily::Int) = (
            float_lit_plan(&first.text),
            literal_family(&operands[1].text),
        ) {
            return (r.to_string(), OperandFamily::Int);
        }
    }
    (first.text.clone(), operand_family(first))
}

/// 操作数类型族：字面量族优先；unsafe（聚合/窗口/子查询）操作数再按
/// 聚合返回类型补证——COUNT 系恒整数族（十六轮①：`COUNT(*) % 0.4::DP`
/// 参照按 int8 解析，旧实现 Unknown 一律 BIZ-0136 误拒合法聚合；
/// 其余聚合/窗口/子查询返回类型依赖参数，仍 Unknown → 显式拒绝）。
fn operand_family(op: &Operand) -> OperandFamily {
    let fam = literal_family(&op.text);
    if fam == OperandFamily::Unknown && op.unsafe_ctx {
        aggregate_family(&op.text)
    } else {
        fam
    }
}

/// `%` 中缀的浮点字面量除数计划；`mod()` 来源恒 NotFloat（数值口径）。
fn float_plan_of(text: &str, via_mod_call: bool) -> FloatLitPlan {
    if via_mod_call {
        FloatLitPlan::NotFloat
    } else {
        float_lit_plan(text)
    }
}

/// unsafe/spec 内联路径的单步：除数字面量可证明性分流（模块头口径），
/// 叠加浮点族 int8 解析（十四轮③）。
/// - Rint + Int acc → rint 整数字面量替换除数走原分流；
/// - Rint + NonInt acc → 原生 fmod（openGauss 数值族口径一致）；
/// - Rint + Unknown acc → BIZ-0136：unsafe 操作数不可重复求值
///   （typeof 分派会二次求值聚合/子查询），族又不可证；
/// - Overflow → rint 超 int8（openGauss 报错）→ BIZ-0136。
fn unsafe_step(
    acc: &str,
    acc_fam: OperandFamily,
    op: &Operand,
    plan: FloatLitPlan,
) -> Result<(String, OperandFamily), EngineError> {
    match plan {
        FloatLitPlan::Overflow | FloatLitPlan::Underflow => Err(EngineError::business(
            136,
            "MOD zero-guard: float divisor out of int8 range",
        )),
        FloatLitPlan::Rint(r) => match acc_fam {
            OperandFamily::Int => {
                if r == 0 {
                    return Ok((acc.to_string(), OperandFamily::Int));
                }
                Ok((format!("{acc} % {r}"), OperandFamily::Int))
            }
            OperandFamily::NonInt => unsafe_literal_step(acc, acc_fam, op),
            OperandFamily::Unknown => Err(EngineError::business(
                136,
                "MOD zero-guard: float divisor with untyped operand",
            )),
        },
        FloatLitPlan::NotFloat => unsafe_literal_step(acc, acc_fam, op),
    }
}

/// unsafe/spec 共用的字面量分流单步（V61 三轮/五轮口径）。
fn unsafe_literal_step(
    acc: &str,
    acc_fam: OperandFamily,
    op: &Operand,
) -> Result<(String, OperandFamily), EngineError> {
    match literal_class(&op.text) {
        LitClass::Zero => Ok((acc.to_string(), acc_fam)),
        LitClass::NonZero | LitClass::Null => Ok((
            format!("{acc} % {}", op.text),
            step_family(acc_fam, literal_family(&op.text)),
        )),
        LitClass::Other => Err(EngineError::business(
            136,
            "MOD zero-guard: aggregate/window/subquery operand \
             with non-literal divisor",
        )),
    }
}

/// 安全路径单步：操作数绑定派生表形态；浮点族除数按 acc 族分流——
/// Int → rint 字面量替换（`a % 2`）；NonInt → 原生 fmod；Unknown →
/// ELSE 内嵌 `typeof` 分派（绑定别名单次求值，分派按类型族选择
/// int8 解析或 fmod，覆盖 `x % 0.4::DP` 列形态）。
/// `via_mod_call`：`mod()` 恒数值口径——浮点可能除数不分派。
fn safe_step(
    acc: &str,
    acc_fam: OperandFamily,
    op: &Operand,
    plan: FloatLitPlan,
    via_mod_call: bool,
) -> Result<(String, OperandFamily), EngineError> {
    let (bind_text, else_expr, int_mod) = match plan {
        // 十七轮③：rint 溢出只在 int8 解析路径报错——整数族 acc 恒拒；
        // 浮点/数值 acc 与浮点除数走 fmod 保留（`1.5::DP % 1e300::DP`=1.5）；
        // Unknown acc 用运行期 typeof 分派（int 行 CAST 溢出自然报错，
        // 与 openGauss 一致）。Underflow 字面量 cast 即错 → 恒拒。
        FloatLitPlan::Overflow => match acc_fam {
            OperandFamily::Int => {
                return Err(EngineError::business(
                    136,
                    "MOD zero-guard: float divisor out of int8 range",
                ));
            }
            OperandFamily::NonInt => (op.text.clone(), String::new(), false),
            OperandFamily::Unknown => (
                op.text.clone(),
                runtime_dispatch_else("__sp_mod_a", "__sp_mod_b"),
                false,
            ),
        },
        FloatLitPlan::Underflow => {
            return Err(EngineError::business(
                136,
                "MOD zero-guard: float divisor out of int8 range",
            ));
        }
        FloatLitPlan::Rint(r) if acc_fam == OperandFamily::Int => {
            (r.to_string(), String::new(), true)
        }
        FloatLitPlan::Rint(_) if acc_fam == OperandFamily::NonInt => {
            (op.text.clone(), String::new(), false)
        }
        FloatLitPlan::Rint(r) => (
            op.text.clone(),
            float_dispatch_else("__sp_mod_a", "__sp_mod_b", r),
            false,
        ),
        // 十七轮①：非字面量除数的运行期类型族分派——openGauss 触发
        // 条件是操作数族而非字面量形态。除数可能为浮点族（Unknown
        // 列/表达式，或含 `::REAL/DOUBLE/FLOAT` cast 的值）时生成
        // typeof 分派：一侧整数族另一侧浮点族 → 双侧 CAST int8
        // （rint 半数向偶与 openGauss 同口径，溢出自然报错）；其余
        // 走内核原生 `%`（数值族 fmod 与 int%int 口径一致）。
        FloatLitPlan::NotFloat => {
            if !via_mod_call
                && literal_class(&op.text) != LitClass::Null
                && (literal_family(&op.text) == OperandFamily::Unknown || has_float_cast(&op.text))
            {
                (
                    op.text.clone(),
                    runtime_dispatch_else("__sp_mod_a", "__sp_mod_b"),
                    false,
                )
            } else {
                (op.text.clone(), String::new(), false)
            }
        }
    };
    let else_part = if else_expr.is_empty() {
        "__sp_mod_a % __sp_mod_b".to_string()
    } else {
        else_expr
    };
    Ok((
        format!(
            "(SELECT CASE WHEN __sp_mod_b = 0 THEN __sp_mod_a \
             ELSE {else_part} END \
             FROM (SELECT {acc} AS __sp_mod_a, {bind_text} AS __sp_mod_b) \
             AS __sp_mod_t)"
        ),
        if int_mod {
            OperandFamily::Int
        } else {
            step_family(acc_fam, literal_family(&op.text))
        },
    ))
}

/// `typeof` 分派的 ELSE 体：类型族为 int2/int4/int8 时走 int8 解析
/// （rint 除数已在改写期算出），其余走内核原生 `%`（数值/浮点族 fmod
/// 与 openGauss 一致）。`a_text`/`b_text` 为操作数表达式文本。
fn float_dispatch_else(a_text: &str, b_text: &str, rint: i64) -> String {
    let int_branch = if rint == 0 {
        a_text.to_string()
    } else {
        format!("CAST({a_text} AS BIGINT) % {rint}")
    };
    format!(
        "CASE WHEN typeof({a_text}) IN ('TINYINT','SMALLINT','INTEGER','BIGINT') \
         THEN {int_branch} ELSE {a_text} % {b_text} END"
    )
}

/// 运行期两侧类型族分派（十七轮①③）：除数值非常量、openGauss 按
/// **运行期操作数族**决定口径——一侧整数族且另一侧浮点族 → 双侧
/// `CAST AS BIGINT`（rint 半数向偶，与 openGauss float→int8 cast
/// 同口径；溢出/下溢由内核 cast 报错，与参照一致）；其余组合
/// （int%int、数值族 fmod、float%float fmod）走内核原生 `%`。
/// `CAST(b AS BIGINT) = 0` 对应 `MOD(n,0)=n`：返回 int8 化被除数。
pub(super) fn runtime_dispatch_else(a_text: &str, b_text: &str) -> String {
    format!(
        "CASE WHEN (typeof({a_text}) IN ('TINYINT','SMALLINT','INTEGER','BIGINT') \
         AND typeof({b_text}) IN ('REAL','FLOAT','DOUBLE','FLOAT4','FLOAT8')) \
         OR (typeof({a_text}) IN ('REAL','FLOAT','DOUBLE','FLOAT4','FLOAT8') \
         AND typeof({b_text}) IN ('TINYINT','SMALLINT','INTEGER','BIGINT')) \
         THEN CASE WHEN CAST({b_text} AS BIGINT) = 0 THEN CAST({a_text} AS BIGINT) \
              ELSE CAST({a_text} AS BIGINT) % CAST({b_text} AS BIGINT) END \
         ELSE {a_text} % {b_text} END"
    )
}

/// 两操作数 `%` 结果的类型族：均 Int → Int；任一 NonInt → NonInt；
/// 否则 Unknown（含 NULL/表达式）。
fn step_family(a: OperandFamily, b: OperandFamily) -> OperandFamily {
    use OperandFamily::*;
    match (a, b) {
        (Int, Int) => Int,
        (Int, NonInt) | (NonInt, Int) | (NonInt, NonInt) => NonInt,
        _ => Unknown,
    }
}

/// 规约（spec）模式折叠：操作数不动位置，永不进派生表——只按除数
/// 字面量可证明性做纯文本处理。`a % 0` → `a`（MOD(n,0)=n 精确）；
/// 非零/NULL 字面量保留内核原生 `%`（两口径一致）；变量/表达式除数
/// 无法证明 ≠0 → BIZ-0136，不静默回落内核 NULL 语义（五轮复审阻断）。
/// 浮点族字面量除数同 unsafe 口径分流（十四轮③），Unknown acc 用
/// `typeof` 分派内联（规约操作数为列引用等确定性表达式）。
fn fold_in_spec(operands: &[Operand], via_mod_call: bool) -> Result<String, EngineError> {
    let (mut acc, mut acc_fam) = first_operand(operands, via_mod_call);
    // 与 fold() 同口径的首操作数 rint 越界检查（十七轮③）
    if !via_mod_call && operands.len() > 1 {
        match float_lit_plan(&operands[0].text) {
            FloatLitPlan::Underflow => {
                return Err(EngineError::business(
                    136,
                    "MOD zero-guard: float operand out of int8 range",
                ));
            }
            FloatLitPlan::Overflow if literal_family(&operands[1].text) == OperandFamily::Int => {
                return Err(EngineError::business(
                    136,
                    "MOD zero-guard: float operand out of int8 range",
                ));
            }
            _ => {}
        }
    }
    for op in &operands[1..] {
        let plan = float_plan_of(&op.text, via_mod_call);
        match plan {
            FloatLitPlan::Overflow => match acc_fam {
                OperandFamily::Int => {
                    return Err(EngineError::business(
                        136,
                        "MOD zero-guard: float divisor out of int8 range",
                    ));
                }
                OperandFamily::NonInt => {
                    acc = format!("{acc} % {}", op.text);
                    acc_fam = OperandFamily::NonInt;
                    continue;
                }
                OperandFamily::Unknown => {
                    acc = runtime_dispatch_else(&acc, &op.text);
                    acc_fam = OperandFamily::Unknown;
                    continue;
                }
            },
            FloatLitPlan::Underflow => {
                return Err(EngineError::business(
                    136,
                    "MOD zero-guard: float divisor out of int8 range",
                ));
            }
            FloatLitPlan::Rint(r) if acc_fam == OperandFamily::Int => {
                if r == 0 {
                    continue;
                }
                acc = format!("{acc} % {r}");
                acc_fam = OperandFamily::Int;
                continue;
            }
            FloatLitPlan::Rint(_) if acc_fam == OperandFamily::NonInt => {
                acc = spec_literal_step(&acc, op)?;
                acc_fam = OperandFamily::NonInt;
                continue;
            }
            FloatLitPlan::Rint(r) => {
                acc = float_dispatch_else(&acc, &op.text, r);
                acc_fam = OperandFamily::Unknown;
                continue;
            }
            // NotFloat 维持字面量分流：规约内无派生表零模守卫，
            // 非字面量除数无法证明 ≠0 → BIZ-0136（五轮复审口径）。
            FloatLitPlan::NotFloat => {}
        }
        let (text, fam) = unsafe_literal_step(&acc, acc_fam, op)?;
        acc = text;
        acc_fam = fam;
    }
    Ok(acc)
}

/// spec 内联路径的单步（与 unsafe_literal_step 同分流，错误消息按
/// 规约上下文）。
fn spec_literal_step(acc: &str, op: &Operand) -> Result<String, EngineError> {
    match literal_class(&op.text) {
        LitClass::Zero => Ok(acc.to_string()),
        LitClass::NonZero | LitClass::Null => Ok(format!("{acc} % {}", op.text)),
        LitClass::Other => Err(EngineError::business(
            136,
            "MOD zero-guard: non-literal divisor inside window/aggregate \
             spec (derived-table binding unavailable)",
        )),
    }
}
