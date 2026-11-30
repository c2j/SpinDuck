//! `%` 浮点族字面量的 openGauss int8 解析与操作数类型族判定（V61 十四轮③）。
//! 从 operand.rs 拆出（AGENTS §3 规模限制）。
//!
//! openGauss A 模式实测（spinduck-gaussdb 容器）：`%` 在**整数族**与
//! **浮点族**（REAL/DOUBLE PRECISION/FLOAT）操作数间按 `int8 % int8`
//! 解析——浮点侧经 rint（IEEE 半数向偶）转 int8，`MOD(n,0)=n` 语义
//! 保留。三族三值互异：`3 % 0.4::DP`=3（rint→0→被除数）、
//! `3 % 1.5::DP`=1（rint→2→3%2）、`3 % 0.4`=0.2（数值族 fmod 口径）、
//! `mod(3,0.4::DP)`=0.2（mod() 恒数值口径）。numeric/decimal 参与时
//! 仍走数值口径（`5.5 % 1.5::DP`=1.0 与 fmod 一致）。

use ogsql_parser::token::tokenizer::Tokenizer;
use ogsql_parser::token::Token;

use super::super::concat::{match_paren, type_suffix_at};
use super::operand::{
    extend_postfix, float_token_out_of_range, numeric_literal_parts, strip_parens,
    DECIMAL_CAST_TYPES, DOUBLE_CAST_TYPES, INT_CAST_TYPES, REAL_CAST_TYPES,
};

// ── V61 十四轮③：int % 浮点族 的 openGauss int8 解析 ──
//
// openGauss A 模式实测（spinduck-gaussdb 容器）：`%` 在**整数族**与
// **浮点族**（REAL/DOUBLE PRECISION/FLOAT）操作数间按 `int8 % int8`
// 解析——浮点侧经 rint（IEEE 半数向偶）转 int8，`MOD(n,0)=n` 语义
// 保留。三族三值互异：`3 % 0.4::DP`=3（rint→0→被除数）、
// `3 % 1.5::DP`=1（rint→2→3%2）、`3 % 0.4`=0.2（数值族 fmod 口径）、
// `mod(3,0.4::DP)`=0.2（mod() 恒数值口径）。numeric/decimal 参与时
// 仍走数值口径（`5.5 % 1.5::DP`=1.0 与 fmod 一致）。

/// `<数值字面量>::<浮点族类型>` 的 rint 计划（仅 `%` 中缀适用——
/// `mod()` 函数与数值族操作数不走此口径）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum FloatLitPlan {
    /// 非浮点族 cast 字面量形态
    NotFloat,
    /// rint(cast 值) 可证且落在 int8 域 → 该整数（0 含下溢/恰零）
    Rint(i64),
    /// rint 超出 int8（openGauss 报 integer out of range）→ BIZ-0136
    Overflow,
    /// cast 目标精度下溢为 0（openGauss 报 out of range）→ BIZ-0136
    Underflow,
}

/// 判定 `text` 是否为 `<数值>::<REAL/DOUBLE/FLOAT 族>` 且给出 rint 值。
/// 值经 f64 往返（rint 为 IEEE 语义，与 openGauss float8→int8 cast
/// 同口径——DuckDB `::BIGINT` cast 实测同为半数向偶）。
pub(crate) fn float_lit_plan(text: &str) -> FloatLitPlan {
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return FloatLitPlan::NotFloat;
    };
    let sig: Vec<usize> = (0..toks.len())
        .filter(|&j| {
            !matches!(
                toks[j].token,
                Token::Comment(_) | Token::Hint(_) | Token::Eof
            )
        })
        .collect();
    // 整体括号包裹不改变值：`(0.4::DP)`/`((1.5::DP))` 与裸形态同口径
    // （十五轮阻断——旧实现尾词元 RParen 越出 suffix.end 判 NotFloat，
    // 落内核 fmod 得 0.2 而非 openGauss int8 解析的 3）。
    let sig = strip_parens(&toks, &sig);
    let Some(p) = sig
        .iter()
        .rposition(|&j| matches!(toks[j].token, Token::Typecast))
    else {
        return FloatLitPlan::NotFloat;
    };
    let tail = &sig[p + 1..];
    let typeish = !tail.is_empty()
        && tail.iter().all(|&j| {
            matches!(
                toks[j].token,
                Token::Ident(_)
                    | Token::QuotedIdent(_)
                    | Token::Keyword(_)
                    | Token::LParen
                    | Token::RParen
                    | Token::Comma
                    | Token::Integer(_)
                    | Token::Float(_)
            )
        });
    if !typeish {
        return FloatLitPlan::NotFloat;
    }
    let Some(suffix) = type_suffix_at(text, &toks, sig[p] + 1) else {
        return FloatLitPlan::NotFloat;
    };
    if !tail.iter().all(|&j| j < suffix.end) {
        return FloatLitPlan::NotFloat;
    }
    let name = suffix.name.as_str();
    if !REAL_CAST_TYPES.contains(&name) && !DOUBLE_CAST_TYPES.contains(&name) {
        return FloatLitPlan::NotFloat;
    }
    // 精度族（十六轮②）：REAL/FLOAT4 与 FLOAT(p≤24) 先按 float4 舍入
    // 再 rint——`1.499999999::REAL` 的 float4 值是 1.5（rint→2），直接
    // f64 解析得 1.499999999（rint→1）→ `3 % …::REAL` 参照 1、旧实现 0。
    // 裸 FLOAT 与 p>24 为双精度（openGauss 实测 `::FLOAT` 与 `::DP` 同值）。
    let single = match name {
        "REAL" | "FLOAT4" => true,
        "FLOAT" => match suffix.params.as_deref() {
            Some([p]) => (1..=24).contains(p),
            None => false,
            _ => return FloatLitPlan::NotFloat,
        },
        _ => false,
    };
    // FLOAT(p)：p>24 为双精度、p≤24 单精度——rint 语义两族一致，不区分
    let base = strip_parens(&toks, &sig[..p]);
    // 词法域外字面量（|指数|>1000、小数位 >16383）在参照侧是语法错误——
    // operand_of 已显式拒绝，此处兜底防御直调（十六轮④）。
    if base
        .iter()
        .any(|&j| matches!(&toks[j].token, Token::Float(s) if float_token_out_of_range(s)))
    {
        return FloatLitPlan::NotFloat;
    }
    let Some((mantissa, exp10)) = numeric_literal_parts(&toks, base) else {
        return FloatLitPlan::NotFloat;
    };
    if mantissa.is_empty() {
        return FloatLitPlan::Rint(0); // 值恰为 0 → rint 0
    }
    // 十进制重建交给 std parse（正确舍入的 f64）——替代 m×10^e 的
    // 中间舍入/下溢吞零（`9.99e-324` 经 powi 分解会被误算成 0）。
    // 负号是独立 Minus 词元（numeric_literal_parts 只取字面量值）——
    // rint 保符号。
    let neg = matches!(base.first().map(|&j| &toks[j].token), Some(Token::Minus));
    let v = format!("{}e{}", mantissa, exp10)
        .parse::<f64>()
        .unwrap_or(f64::INFINITY);
    // 非零尾数解析为 0 = f64 下溢——openGauss cast 报 out of range
    if v == 0.0 {
        return FloatLitPlan::Underflow;
    }
    let v = if neg { -v } else { v };
    if !v.is_finite() {
        return FloatLitPlan::Overflow;
    }
    // float4 精度族：先按 f32（round-to-nearest-even）舍入再转 f64 rint；
    // f32 下溢为 0 同样对应 openGauss out of range 错误。
    let v = if single {
        let v32 = v as f32;
        if v32 == 0.0 {
            return FloatLitPlan::Underflow;
        }
        v32 as f64
    } else {
        v
    };
    let r = v.round_ties_even();
    // int8 域 [-2^63, 2^63)；f64 端点 2^63 精确可表示
    if r < -9_223_372_036_854_775_808.0 || r >= 9_223_372_036_854_775_808.0 {
        return FloatLitPlan::Overflow;
    }
    FloatLitPlan::Rint(r as i64)
}

/// `%` 操作数的类型族（仅需三值）：整数族 / 非整数族（数值或浮点）/
/// 不可证。openGauss int8 解析的触发条件是"一侧整数族且另一侧浮点族"——
/// 数值族（DECIMAL/NUMERIC/NUMBER）参与时仍走数值口径。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum OperandFamily {
    /// 整数族：整数字面量、`::<INT 族>` cast（cast 强制类型，基底不限）
    Int,
    /// 非整数族：小数/科学计数 literals、`::<DECIMAL/NUMERIC/NUMBER>` 与
    /// `::<REAL/DOUBLE/FLOAT 族>` cast
    NonInt,
    /// 其余（列/表达式/字符串等）→ typeof 分派或显式拒绝
    Unknown,
}

/// 操作数文本的类型族判定（十四轮③）。`::type` 后缀被
/// `type_suffix_at` 整体消费时按类型名归族；裸数值字面量按词元归族；
/// 其余 Unknown。
pub(crate) fn literal_family(text: &str) -> OperandFamily {
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return OperandFamily::Unknown;
    };
    let sig: Vec<usize> = (0..toks.len())
        .filter(|&j| {
            !matches!(
                toks[j].token,
                Token::Comment(_) | Token::Hint(_) | Token::Eof
            )
        })
        .collect();
    // 与 float_lit_plan 同口径：整体括号先剥（`(x::BIGINT)` 属 Int 族）
    let sig = strip_parens(&toks, &sig);
    if let Some(p) = sig
        .iter()
        .rposition(|&j| matches!(toks[j].token, Token::Typecast))
    {
        let tail = &sig[p + 1..];
        let typeish = !tail.is_empty()
            && tail.iter().all(|&j| {
                matches!(
                    toks[j].token,
                    Token::Ident(_)
                        | Token::QuotedIdent(_)
                        | Token::Keyword(_)
                        | Token::LParen
                        | Token::RParen
                        | Token::Comma
                        | Token::Integer(_)
                        | Token::Float(_)
                )
            });
        if typeish {
            if let Some(suffix) = type_suffix_at(text, &toks, sig[p] + 1) {
                if tail.iter().all(|&j| j < suffix.end) {
                    return family_of_type_name(&suffix.name);
                }
            }
        }
        return OperandFamily::Unknown;
    }
    let base = strip_parens(&toks, sig);
    match base {
        [j] => match &toks[*j].token {
            Token::Integer(_) => OperandFamily::Int,
            Token::Float(_) => OperandFamily::NonInt,
            _ => OperandFamily::Unknown,
        },
        [m, j] if matches!(toks[*m].token, Token::Minus | Token::Plus) => match &toks[*j].token {
            Token::Integer(_) => OperandFamily::Int,
            Token::Float(_) => OperandFamily::NonInt,
            _ => OperandFamily::Unknown,
        },
        _ => OperandFamily::Unknown,
    }
}

/// unsafe 操作数的结果类型族补证（十六轮①）：仅 `COUNT(...)` 聚合
/// 可证整数族（bigint）；其余聚合/窗口/子查询返回类型依赖参数 →
/// Unknown。要求操作数**整体**就是一次 COUNT 调用加可选后缀
/// （OVER/FILTER/WITHIN GROUP）——`COUNT(*)+0.5` 这类复合表达式
/// 不得误判（其和为数值族，float 除数应走数值口径）。
/// `COUNT(*) % 0.4::DP` 参照按 int8 解析（rint→0 → MOD(n,0)=n），
/// 旧实现 Unknown 一律 BIZ-0136 误拒合法聚合。
pub(crate) fn aggregate_family(text: &str) -> OperandFamily {
    use OperandFamily::*;
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return Unknown;
    };
    if toks
        .iter()
        .any(|t| matches!(t.token, Token::Comment(_) | Token::Hint(_)))
    {
        return Unknown;
    }
    let sig: Vec<usize> = (0..toks.len())
        .filter(|&j| !matches!(toks[j].token, Token::Eof))
        .collect();
    let sig = strip_parens(&toks, &sig);
    let Some(&first) = sig.first() else {
        return Unknown;
    };
    // 十七轮②：`"count"(*)` 引号聚合名同样是聚合调用——QuotedIdent
    // 此前漏判 → unsafe 判定与族判定双漏，聚合被移入无 FROM 派生表。
    // 引号名大小写敏感：只有小写规范拼写才命中聚合（`"COUNT"` 在
    // openGauss 是不存在的函数名，不得按聚合处理）。
    let agg = match &toks[first].token {
        Token::Ident(s) => s.to_ascii_uppercase(),
        Token::QuotedIdent(s) if s.chars().all(|c| c.is_ascii_lowercase()) => {
            s.to_ascii_uppercase()
        }
        Token::QuotedIdent(_) => return Unknown,
        Token::Keyword(_) => {
            text[toks[first].span.start..toks[first].span.end].to_ascii_uppercase()
        }
        _ => return Unknown,
    };
    if agg != "COUNT" {
        return aggregate_arg_family(text, &toks, sig, &agg);
    }
    let Some(&lp) = sig.get(1) else {
        return Unknown;
    };
    if !matches!(toks[lp].token, Token::LParen) {
        return Unknown;
    }
    if match_paren(&toks, lp).is_none() {
        return Unknown;
    }
    // 括号闭合后只允许聚合后缀（OVER/FILTER/WITHIN GROUP 连同其
    // 规约括号）；typecast（`COUNT(*)::VARCHAR`）与任何其他词元
    // 都使族不可证。判定在 sig（已剥外层括号）空间：后缀消费必须
    // 覆盖 sig 末尾词元，下标比较用 toks 坐标。
    let close = match_paren(&toks, lp).unwrap_or(toks.len());
    let j = extend_postfix(text, &toks, close);
    match sig.last() {
        Some(&last) if j > last => Int,
        _ => Unknown,
    }
}

/// 十七轮⑥：`SUM`/`MIN`/`MAX` 的**整数字面量实参**可证整数族
/// （`SUM(1)`→bigint、`MIN(1)`/`MAX(1)`→同型 int）；其余聚合与
/// 非字面量/小数实参返回类型依赖上下文 → Unknown。
fn aggregate_arg_family(
    text: &str,
    toks: &[ogsql_parser::token::TokenWithSpan],
    sig: &[usize],
    agg: &str,
) -> OperandFamily {
    use OperandFamily::*;
    if !matches!(agg, "SUM" | "MIN" | "MAX") {
        return Unknown;
    }
    let Some(&lp) = sig.get(1) else {
        return Unknown;
    };
    if !matches!(toks[lp].token, Token::LParen) {
        return Unknown;
    }
    let Some(close) = match_paren(toks, lp) else {
        return Unknown;
    };
    // 实参区间须为单个整数字面量（可带符号/括号）：`SUM(1)`/`MIN(-2)`
    if close < lp + 3 {
        return Unknown;
    }
    let inner = &text[toks[lp + 1].span.start..toks[close - 2].span.end];
    if literal_family(inner) != OperandFamily::Int {
        return Unknown;
    }
    let j = extend_postfix(text, toks, close);
    match sig.last() {
        Some(&last) if j > last => Int,
        _ => Unknown,
    }
}

/// 操作数文本是否含浮点族 `::` cast 后缀（REAL/FLOAT/DOUBLE 族，
/// 不含 DECIMAL/NUMERIC）——十七轮①：`'1.5'::DP`、`x::DP` 这类
/// 非字面量值无法静态 rint，但运行期类型族确定为浮点，须走
/// typeof 分派而非内核原生 `%`。
pub(crate) fn has_float_cast(text: &str) -> bool {
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return false;
    };
    toks.iter().enumerate().any(|(i, tws)| {
        matches!(tws.token, Token::Typecast)
            && type_suffix_at(text, &toks, i + 1).is_some_and(|s| {
                REAL_CAST_TYPES.contains(&s.name.as_str())
                    || DOUBLE_CAST_TYPES.contains(&s.name.as_str())
            })
    })
}

/// 类型名 → 操作数族：整数族 / 非整数族 / 不可证。
fn family_of_type_name(name: &str) -> OperandFamily {
    let n = name.trim_matches('"');
    if INT_CAST_TYPES.contains(&n) {
        OperandFamily::Int
    } else if DECIMAL_CAST_TYPES.contains(&n)
        || REAL_CAST_TYPES.contains(&n)
        || DOUBLE_CAST_TYPES.contains(&n)
    {
        OperandFamily::NonInt
    } else {
        OperandFamily::Unknown
    }
}
