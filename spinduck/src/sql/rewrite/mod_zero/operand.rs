//! MOD 零守卫的操作数上下文判定：unsafe（聚合/窗口/子查询）与
//! 除数字面量分类、聚合后缀粘合。从 mod_zero.rs 拆出（规模限制）。

use ogsql_parser::token::tokenizer::Tokenizer;
use ogsql_parser::token::{Token, TokenWithSpan};

use super::super::concat::{match_paren, type_suffix_at, word};
use super::is_lparen;
use super::operand_cast::cast_literal_class;

// cast 零性节的类型常量/工具经此处再导出（floatlit 等沿用 operand 路径）
pub(super) use super::operand_cast::{
    float_token_out_of_range, has_out_of_range_float, numeric_literal_parts, strip_parens,
    DECIMAL_CAST_TYPES, DOUBLE_CAST_TYPES, INT_CAST_TYPES, REAL_CAST_TYPES,
};

fn is_keyword(text: &str, tws: &TokenWithSpan, w: &str) -> bool {
    matches!(&tws.token, Token::Keyword(_)) && word(text, tws) == w
}

/// 聚合/窗口后缀并入主元：`OVER [名] [(规约)]`、`FILTER (…)`、
/// `WITHIN GROUP (…)` 是操作数的一部分。`primary_end` 不识别这些后缀，
/// 若不粘合，`OVER ()` 的空括号会被当成独立主元、错位成为 `%` 左操作数
/// （V61 三轮复审阻断③：改写产物注入 OVER 内部 → KERNEL-0010）。
pub(super) fn extend_postfix(text: &str, toks: &[TokenWithSpan], mut j: usize) -> usize {
    loop {
        let Some(tws) = toks.get(j) else {
            return j;
        };
        if !matches!(&tws.token, Token::Keyword(_)) {
            return j;
        }
        match word(text, tws).as_str() {
            "OVER" => {
                j += 1;
                // 可选窗口名（`OVER w` / `OVER w (…)`）
                if matches!(
                    toks.get(j).map(|t| &t.token),
                    Some(Token::Ident(_) | Token::QuotedIdent(_))
                ) {
                    j += 1;
                }
                if is_lparen(toks.get(j)) {
                    match match_paren(toks, j) {
                        Some(c) => j = c,
                        None => return j,
                    }
                }
            }
            "FILTER" => {
                j += 1;
                if !is_lparen(toks.get(j)) {
                    return j;
                }
                match match_paren(toks, j) {
                    Some(c) => j = c,
                    None => return j,
                }
            }
            "WITHIN" => {
                j += 1;
                if !(toks.get(j).is_some_and(|t| is_keyword(text, t, "GROUP"))) {
                    return j;
                }
                j += 1;
                if !is_lparen(toks.get(j)) {
                    return j;
                }
                match match_paren(toks, j) {
                    Some(c) => j = c,
                    None => return j,
                }
            }
            _ => return j,
        }
    }
}

/// DuckDB 1.5.5 聚合函数名集（pin 版本，V6 内核升级时复评）。
/// 误判方向只会偏向 unsafe（字面量非零除数仍走内核原生、其余显式拒绝），
/// 不会产生错误改写；`min(a,b)`/`max(a,b)` 标量多参形态属已知误判。
const AGG_NAMES: &[&str] = &[
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "VAR_POP",
    "VAR_SAMP",
    "VARIANCE",
    "COVAR_POP",
    "COVAR_SAMP",
    "CORR",
    "BOOL_AND",
    "BOOL_OR",
    "EVERY",
    "STRING_AGG",
    "ARRAY_AGG",
    "LISTAGG",
    "GROUP_CONCAT",
    "JSON_AGG",
    "JSON_OBJECT_AGG",
    "JSON_GROUP_ARRAY",
    "JSON_GROUP_OBJECT",
    "GROUPING",
    "GROUPING_ID",
    "PERCENTILE_CONT",
    "PERCENTILE_DISC",
    "MODE",
    "ENTROPY",
    "FIRST",
    "LAST",
    "ANY_VALUE",
    "ARG_MIN",
    "ARG_MAX",
    "APPROX_COUNT_DISTINCT",
    "APPROX_SUM",
    "APPROX_AVG",
    "KAHAN_SUM",
    "PRODUCT",
    "REGR_AVGX",
    "REGR_AVGY",
    "REGR_COUNT",
    "REGR_INTERCEPT",
    "REGR_R2",
    "REGR_SLOPE",
    "REGR_SXX",
    "REGR_SXY",
    "REGR_SYY",
    "QUANTILE_CONT",
    "QUANTILE_DISC",
    "MEDIAN",
    "HISTOGRAM",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
];

/// 操作数是否含聚合函数/窗口（OVER）/子查询——此类操作数不能移入
/// 无 FROM 派生表（V61）。保守方向：宁可误判 unsafe（字面量非零除数仍
/// 走内核原生、其余显式拒绝），不放过真实聚合。
pub(crate) fn operand_unsafe(text: &str) -> bool {
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return true; // 无法词法分析 → 保守按 unsafe
    };
    for (i, tws) in toks.iter().enumerate() {
        match &tws.token {
            Token::Ident(s) => {
                let w = s.to_ascii_uppercase();
                if w == "OVER" {
                    return true;
                }
                if AGG_NAMES.contains(&w.as_str()) && next_is_lparen(&toks, i + 1) {
                    return true;
                }
            }
            Token::Keyword(_) => {
                let w = text[tws.span.start..tws.span.end].to_ascii_uppercase();
                if w == "OVER" {
                    return true;
                }
                if AGG_NAMES.contains(&w.as_str()) && next_is_lparen(&toks, i + 1) {
                    return true;
                }
            }
            // 十七轮②：`"count"(*)` 引号聚合调用——unsafe 判定漏掉
            // QuotedIdent 会让聚合被绑进无 FROM 派生表（基数改变）。
            // 只查聚合名：`"OVER"` 是标识符不是窗口子句。
            Token::QuotedIdent(s) => {
                if AGG_NAMES.contains(&s.to_ascii_uppercase().as_str())
                    && next_is_lparen(&toks, i + 1)
                {
                    return true;
                }
            }
            Token::LParen => {
                // `( SELECT|WITH …` 标量/存在子查询 → unsafe；分组括号与
                // 普通函数实参安全
                if let Some(close) = match_paren(&toks, i) {
                    if let Some(first) = next_significant(&toks, i + 1) {
                        if first < close && matches!(&toks[first].token, Token::Keyword(_)) {
                            let w = text[toks[first].span.start..toks[first].span.end]
                                .to_ascii_uppercase();
                            if w == "SELECT" || w == "WITH" {
                                return true;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// `i` 起下一个非注释/提示词元下标。
pub(super) fn next_significant(toks: &[TokenWithSpan], i: usize) -> Option<usize> {
    (i..toks.len()).find(|&j| {
        !matches!(
            toks[j].token,
            Token::Comment(_) | Token::Hint(_) | Token::Eof
        )
    })
}

fn next_is_lparen(toks: &[TokenWithSpan], i: usize) -> bool {
    next_significant(toks, i)
        .map(|j| matches!(toks[j].token, Token::LParen))
        .unwrap_or(false)
}

/// 除数操作数的字面量分类（V61 分流依据）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LitClass {
    /// 字面量 0（含 -0/0.0）：`x % 0` = x
    Zero,
    /// 非零数值字面量：除数不可能为 0，内核原生 `%` 即正确口径
    NonZero,
    /// NULL 字面量：两侧皆得 NULL
    Null,
    /// 其余（变量/表达式/不可判定）
    Other,
}

/// 剥掉整体包裹的冗余括号与 `::TYPE[(…)]` 类型后缀后分类
/// （`(2)`/`2::int`/`(0)::int` 视同 `2`/`0`——七轮复审阻断 1 矩阵口径）。
pub(crate) fn literal_class(text: &str) -> LitClass {
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return LitClass::Other;
    };
    let mut sig: Vec<usize> = (0..toks.len())
        .filter(|&j| {
            !matches!(
                toks[j].token,
                Token::Comment(_) | Token::Hint(_) | Token::Eof
            )
        })
        .collect();
    loop {
        // 剥 `::TYPE[(…)]` 类型后缀：Typecast 之后只允许类型名词元与
        // 可选 `(精度,标度)` 参数组——`0::int`/`0::decimal(10,2)` 与字面量
        // `0` 同零性；剥不净（尾部有非类型词元）则不剥、走常规分类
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
                // V61 八轮复审阻断 1：`数值 :: 类型` 的零性按 **cast 后值**
                // 判定——`0.4::INTEGER` 四舍五入得 0 → Zero（旧实现剥 cast
                // 按 0.4 判 NonZero → 内核 % 静默 NULL，参照返回被除数）。
                // 类型名+参数组须被 `type_suffix_at` 整体消费，否则无法
                // 证明 → Other（unsafe/spec 分支显式 BIZ-0136）。
                return match type_suffix_at(text, &toks, sig[p] + 1) {
                    Some(suffix) if tail.iter().all(|&j| j < suffix.end) => {
                        cast_literal_class(text, &toks, &sig[..p], &suffix)
                    }
                    _ => LitClass::Other,
                };
            }
        }
        if sig.len() >= 2
            && matches!(toks[sig[0]].token, Token::LParen)
            && matches!(toks[*sig.last().unwrap()].token, Token::RParen)
            && match_paren(&toks, sig[0]) == Some(sig[sig.len() - 1] + 1)
        {
            sig.remove(0);
            sig.pop();
            continue;
        }
        if sig.is_empty() {
            return LitClass::Other;
        }
        let refs: Vec<&TokenWithSpan> = sig.iter().map(|&j| &toks[j]).collect();
        return classify_tokens(text, &refs);
    }
}

fn classify_tokens(text: &str, sig: &[&TokenWithSpan]) -> LitClass {
    /// 词元数值是否为 0（Integer 为 i64，Float 为字符串形态；符号不影响零性）
    fn is_zero(t: &Token) -> Option<bool> {
        match t {
            Token::Integer(v) => Some(*v == 0),
            Token::Float(s) => s.parse::<f64>().ok().map(|v| v == 0.0),
            _ => None,
        }
    }
    let cls = |t: &Token| match is_zero(t) {
        Some(true) => LitClass::Zero,
        Some(false) => LitClass::NonZero,
        None => LitClass::Other,
    };
    match sig {
        [t] => match &t.token {
            Token::Integer(_) | Token::Float(_) => cls(&t.token),
            Token::Keyword(_) | Token::Ident(_) => {
                if text[t.span.start..t.span.end].eq_ignore_ascii_case("null") {
                    LitClass::Null
                } else {
                    LitClass::Other
                }
            }
            _ => LitClass::Other,
        },
        // 一元 +/- 不改变零性：`-0`/`+0` 仍是 0
        [m, n] if matches!(m.token, Token::Minus | Token::Plus) => cls(&n.token),
        _ => LitClass::Other,
    }
}
