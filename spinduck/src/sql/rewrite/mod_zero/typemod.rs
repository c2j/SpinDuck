//! `::type[(…)]` typemod 合法性判定与 MOD 操作数区间定位（V61 九轮起）。
//! 从 operand.rs 拆出（AGENTS §3 规模限制）。
//!
//! 两个职责：
//! - `typemod_legal*`：openGauss 口径的类型-参数组合法性表——不收参数
//!   组的类型族带参、重复参数组毒化、越界参数一律非法（BIZ-0136）；
//! - `mod_operand_regions`：注册入口词元流上 `%`/`mod()` 的实际操作数
//!   区间——dialect gate 只对这些区间做 typemod 总检（十四轮②收窄）。

use ogsql_parser::token::tokenizer::Tokenizer;
use ogsql_parser::token::{Token, TokenWithSpan};

use super::super::concat::{match_paren, primary_end, type_suffix_at};
use super::is_lparen;
use super::operand::{extend_postfix, next_significant};

/// typemod 合法性（openGauss 口径，九轮复审；十一轮复审补全族表）：
/// - DECIMAL/NUMERIC/DEC 收 `(p)`/`(p,s)`——1≤p≤1000、0≤s≤p；
/// - FLOAT 收单参 p∈1..=53（p>24 为双精度语义）；
/// - 字符族（VARCHAR/CHARACTER VARYING/CHARACTER/CHAR/BPCHAR 及
///   NATIONAL/NCHAR 变体）收 `(n)`，n≥1；
/// - 时间族（TIME/TIMESTAMP [WITH|WITHOUT] TIME ZONE 及 TIMETZ/
///   TIMESTAMPTZ 简写）收 `(p)`，0≤p≤6；
/// - BIT/VARBIT 收 `(n)`，n≥1；
/// - 其余类型族（整数族、DOUBLE PRECISION、REAL/FLOAT4/FLOAT8、
///   TEXT、DATE、BOOLEAN、UUID、JSON、INTERVAL 等）一律不收参数组
///   ——出现即非法。params=None（无参数组）恒合法；Some(空 vec)
///   （空组/非整数参数/重复参数组毒化）对所有族均非法。
pub(super) fn typemod_legal(name: &str, params: Option<&[i64]>) -> bool {
    let Some(p) = params else {
        return true;
    };
    match name.trim_matches('"') {
        "DECIMAL" | "NUMERIC" | "DEC" | "NUMBER" => match p {
            [prec] => (1..=1000).contains(prec),
            [prec, s] => (1..=1000).contains(prec) && (0..=*prec).contains(s),
            _ => false,
        },
        "FLOAT" => matches!(p, [prec] if (1..=53).contains(prec)),
        "VARCHAR"
        | "VARCHAR2"
        | "NVARCHAR2"
        | "CHARACTER VARYING"
        | "CHAR VARYING"
        | "NCHAR VARYING"
        | "NATIONAL CHARACTER VARYING" => matches!(p, [n] if *n >= 1),
        "CHARACTER" | "CHAR" | "BPCHAR" | "NCHAR" | "NATIONAL CHARACTER" => {
            matches!(p, [n] if *n >= 1)
        }
        // 十七轮⑤：openGauss 对 p>6 是 WARNING 截断到 6（参照
        // `TIME '12:00'::TIME(7)` 返回 7 + 警告），不是语法错误——
        // 负精度仍非法。
        "TIME"
        | "TIMETZ"
        | "TIME WITH TIME ZONE"
        | "TIME WITHOUT TIME ZONE"
        | "TIMESTAMP"
        | "TIMESTAMPTZ"
        | "TIMESTAMP WITH TIME ZONE"
        | "TIMESTAMP WITHOUT TIME ZONE" => matches!(p, [prec] if *prec >= 0),
        "BIT" | "BIT VARYING" | "VARBIT" => matches!(p, [n] if *n >= 1),
        _ => false,
    }
}

/// 时间族类型名（与 typemod_legal 时间臂同集）。
const TIME_TYPE_NAMES: &[&str] = &[
    "TIME",
    "TIMETZ",
    "TIME WITH TIME ZONE",
    "TIME WITHOUT TIME ZONE",
    "TIMESTAMP",
    "TIMESTAMPTZ",
    "TIMESTAMP WITH TIME ZONE",
    "TIMESTAMP WITHOUT TIME ZONE",
];

/// 十七轮⑤：openGauss 对时间族 `p>6` WARNING 截断到 6（合法语法，
/// bare `TIME`/`TIMESTAMP` 默认精度即 6，值语义一致）；但 DuckDB
/// 内核 TIME/TIMESTAMP **不接受任何参数组**（Binder Error）——
/// 改写层把 `::TIME(7)`/`::TIMESTAMP(9)` 的参数组剥除归一为裸类型。
/// 仅处理 p>6：p≤6 的精度截断语义 DuckDB 无法表达，维持原样交内核。
pub(super) fn strip_truncated_time_typemod(text: &str) -> String {
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return text.to_string();
    };
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    for (i, tws) in toks.iter().enumerate() {
        if !matches!(tws.token, Token::Typecast) {
            continue;
        }
        let Some(s) = type_suffix_at(text, &toks, i + 1) else {
            continue;
        };
        if !TIME_TYPE_NAMES.contains(&s.name.as_str()) {
            continue;
        }
        if !matches!(s.params.as_deref(), Some([p]) if *p > 6) {
            continue;
        }
        // 参数组 `(p)` 的词元区间：suffix 内首个 LParen 到其配对 RParen
        for k in (i + 1)..s.end {
            if matches!(toks[k].token, Token::LParen) {
                if let Some(c) = match_paren(&toks, k) {
                    cuts.push((toks[k].span.start, toks[c - 1].span.end));
                }
                break;
            }
        }
    }
    if cuts.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    for (s, e) in cuts {
        out.push_str(&text[pos..s]);
        pos = e;
    }
    out.push_str(&text[pos..]);
    out
}

/// 操作数文本内全部 `::type[(…)]` 后缀的 typemod 合法性总检
/// （十一轮复审）：安全路径不经 `literal_class`，非法参数组会原样进
/// 绑定形态——DuckDB 对多数 typemod 不校验直接静默接受，与 openGauss
/// 语法错误分歧。返回 false = 存在非法类型后缀（调用方 BIZ-0136）。
/// `::` 后无法解析为类型名的形态不判（交内核报错）。
pub(crate) fn typemod_legal_in_text(text: &str) -> bool {
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return true; // 词法失败交内核
    };
    typemod_legal_in_tokens(text, &toks)
}

/// `typemod_legal_in_text` 的词元版：供词元层 gate（dialect.rs）对
/// 注册入口的原始词元流直接复用——PL `sql_text`/formatter 均有损，
/// 参数组证据只在注册入口词元里完整（十三轮复审）。
pub(crate) fn typemod_legal_in_tokens(text: &str, toks: &[TokenWithSpan]) -> bool {
    toks.iter().enumerate().all(|(i, tws)| {
        !matches!(tws.token, Token::Typecast)
            || match type_suffix_at(text, toks, i + 1) {
                Some(s) => typemod_legal(&s.name, s.params.as_deref()),
                None => true,
            }
    })
}

// ── V61 十四轮②：注册入口词元流的 MOD 操作数区间定位 ──

/// `i` 前最近的非注释/提示词元下标。
fn prev_significant(toks: &[TokenWithSpan], i: usize) -> Option<usize> {
    (0..i).rev().find(|&j| {
        !matches!(
            toks[j].token,
            Token::Comment(_) | Token::Hint(_) | Token::Eof
        )
    })
}

/// `i` 处是否 `mod(` 调用起点（与 mod_spans 的 is_mod_ident 同口径）。
fn is_mod_call_at(toks: &[TokenWithSpan], i: usize) -> bool {
    matches!(&toks[i].token, Token::Ident(s) if s.eq_ignore_ascii_case("mod"))
        && is_lparen(toks.get(i + 1))
}

/// 注册入口词元流上定位全部 `%` 中缀与 `mod()` 调用的**操作数区间**
/// （词元下标 [s,e)）——十四轮②：typemod gate 只检实际 MOD 操作数，
/// 例程别处的合法 cast 不受影响（`SELECT 7 % 3` 与
/// `SELECT 1::NUMBER(10,0)` 同例程共存不再误拒）。
///
/// 覆盖与 `mod_spans`/`operand_of` 同口径：主元区间（`primary_end`
/// 含 `::type` 后缀，再粘合 OVER/FILTER/WITHIN GROUP postfix）邻接
/// `%` 的两侧 + `mod(...)` 调用整体（实参区间在主元表内不单独邻接，
/// 故整调标注）。逐位试探不跳步：括号/调用内部的嵌套主元同样产出
/// 区间，保证 `f(x % y::T(p))` 内层操作数被检。
pub(crate) fn mod_operand_regions(text: &str, toks: &[TokenWithSpan]) -> Vec<(usize, usize)> {
    let mut regions: Vec<(usize, usize)> = Vec::new();
    for i in 0..toks.len() {
        if let Some(raw) = primary_end(text, toks, i) {
            let end = extend_postfix(text, toks, raw);
            let prev_pct =
                prev_significant(toks, i).is_some_and(|p| matches!(toks[p].token, Token::Percent));
            let next_pct = next_significant(toks, end)
                .is_some_and(|n| matches!(toks[n].token, Token::Percent));
            if prev_pct || next_pct {
                regions.push((i, end));
            }
        }
        if is_mod_call_at(toks, i) {
            if let Some(close) = match_paren(toks, i + 1) {
                regions.push((i, close));
            }
        }
    }
    regions.sort_unstable();
    regions.dedup();
    regions
}
