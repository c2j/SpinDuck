//! `数值 :: 类型` cast 后零性分类与数值字面量部件解析（V61 八轮起）。
//! 从 operand.rs 拆出（AGENTS §3 规模限制）。
//!
//! 职责：`cast_literal_class`（cast 后值判零）、`numeric_literal_parts`
//! （字面量→(尾数,指数)）、`float_token_out_of_range`/`has_out_of_range_float`
//! （openGauss 数值词法域）、`cmp_scaled_int`/`round_zero_class`/
//! `float_cast_class`（阈值比较与舍入判零）。

use std::cmp::Ordering;

use ogsql_parser::token::tokenizer::Tokenizer;
use ogsql_parser::token::{Token, TokenWithSpan};

use super::super::concat::{match_paren, TypeSuffix};
use super::operand::LitClass;
use super::typemod::typemod_legal;

// ── V61 八轮：`数值 :: 类型` 的 cast 后零性 ──

/// 整数族类型名（cast 语义：四舍五入、半数远离零——DuckDB 1.5.5 实测
/// `0.5::int`→1、`2.5::int`→3、`-0.5::int`→-1，与 openGauss 同口径）。
pub(super) const INT_CAST_TYPES: &[&str] = &[
    "INT", "INTEGER", "INT2", "INT4", "INT8", "SMALLINT", "BIGINT", "TINYINT",
];
/// DECIMAL/NUMERIC/DEC/NUMBER：按 `(p,s)` 的 s 位小数舍入；裸形态
/// （无参数）两侧口径不一 → Other。NUMBER 为 Oracle 方言别名，openGauss
/// A 模式按 numeric 同口径（十四轮复审①：`1::NUMBER(10,0)` 合法）。
pub(super) const DECIMAL_CAST_TYPES: &[&str] = &["DECIMAL", "NUMERIC", "DEC", "NUMBER"];
/// 单精度浮点族：最小正规数 ~1.18e-38，保守界取 1e-37。
pub(super) const REAL_CAST_TYPES: &[&str] = &["FLOAT", "REAL", "FLOAT4"];
/// 双精度浮点族：最小正规数 ~2.2e-308，保守界取 1e-300。
pub(super) const DOUBLE_CAST_TYPES: &[&str] = &["DOUBLE", "DOUBLE PRECISION", "FLOAT8"];

/// `base_sig :: suffix` 的零性分类：基底须为数值字面量（可带一元
/// 符号/整体括号）或 NULL；类型按族判定 cast 后值，无法证明 → Other。
pub(super) fn cast_literal_class(
    text: &str,
    toks: &[TokenWithSpan],
    base_sig: &[usize],
    suffix: &TypeSuffix,
) -> LitClass {
    let base = strip_parens(toks, base_sig);
    if is_null_literal(text, toks, base) {
        return LitClass::Null; // NULL::type 恒为 NULL
    }
    let Some((mantissa, exp10)) = numeric_literal_parts(toks, base) else {
        return LitClass::Other;
    };
    let name = suffix.name.as_str();
    // 九轮复审：非法 typemod 不得静默分类——`0.4::DECIMAL(0,0)` 判 Zero
    // 会让 unsafe 路径丢弃除数文本，掩盖内核本应报的类型错误；统一 Other
    // 交既有分流（unsafe/spec → BIZ-0136；安全操作数不经此函数，内核
    // 照常报类型错误）。
    if !typemod_legal(name, suffix.params.as_deref()) {
        return LitClass::Other;
    }
    if INT_CAST_TYPES.contains(&name) {
        return round_zero_class(&mantissa, exp10, 0);
    }
    if DECIMAL_CAST_TYPES.contains(&name) {
        // 裸 DECIMAL（无参数组）两侧口径不一 → Other；(p) 即 s=0、(p,s) 按 s
        let scale = match suffix.params.as_deref() {
            Some([_]) => 0,
            Some([_, s]) => *s,
            _ => return LitClass::Other,
        };
        return round_zero_class(&mantissa, exp10, scale);
    }
    if REAL_CAST_TYPES.contains(&name) || DOUBLE_CAST_TYPES.contains(&name) {
        // FLOAT(p)：p>24 为双精度语义（下溢界放宽到 1e-300）；裸 FLOAT
        // 在 PG/openGauss 实为双精度，但保守按 REAL 界处理（只多拒不误放）
        let is_double = DOUBLE_CAST_TYPES.contains(&name)
            || matches!(suffix.params.as_deref(), Some([p]) if *p > 24);
        return float_cast_class(&mantissa, exp10, is_double);
    }
    LitClass::Other
}

/// 剥掉 sig 首尾整体包裹的冗余括号（`(0.4)` → `0.4`）。
pub(super) fn strip_parens<'a>(toks: &[TokenWithSpan], mut sig: &'a [usize]) -> &'a [usize] {
    while sig.len() >= 2
        && matches!(toks[sig[0]].token, Token::LParen)
        && matches!(toks[sig[sig.len() - 1]].token, Token::RParen)
        && match_paren(toks, sig[0]) == Some(sig[sig.len() - 1] + 1)
    {
        sig = &sig[1..sig.len() - 1];
    }
    sig
}

/// 基底是否 NULL 字面量（`NULL`/`null`，Keyword 或 Ident 形态）。
fn is_null_literal(text: &str, toks: &[TokenWithSpan], sig: &[usize]) -> bool {
    matches!(sig, [j] if {
        let t = &toks[*j];
        matches!(t.token, Token::Keyword(_) | Token::Ident(_))
            && text[t.span.start..t.span.end].eq_ignore_ascii_case("null")
    })
}

/// 数值字面量 → (尾数数字串 M（无前导零，空串=值恰为 0）, 十进制指数 e)，
/// 值 = M × 10^e。返回 None = 非数值字面量基底。
pub(super) fn numeric_literal_parts(
    toks: &[TokenWithSpan],
    sig: &[usize],
) -> Option<(String, i64)> {
    let s = strip_parens(toks, sig);
    let lit = match s {
        [j] => *j,
        [m, j] if matches!(toks[*m].token, Token::Minus | Token::Plus) => *j,
        _ => return None,
    };
    match &toks[lit].token {
        // Integer(i64)：用值本身（兼容 0x 十六进制等 span 文本形态）
        Token::Integer(v) => Some((v.unsigned_abs().to_string(), 0)),
        Token::Float(f) => parse_decimal(f),
        _ => None,
    }
}

/// 十进制浮点字面量文本 → (M, e)：`[-]D*[.D*][eE[-]D+]`。
/// M 为去前导零的有效数字串（空串 = 值恰为 0）；指数 e 含小数位与
/// 科学计数综合（值 = M × 10^e）。
fn parse_decimal(s: &str) -> Option<(String, i64)> {
    let (mant, exp) = match s.find(['e', 'E']) {
        Some(k) => (&s[..k], s[k + 1..].parse::<i64>().ok()?),
        None => (s, 0),
    };
    let mant = mant
        .strip_prefix('-')
        .or_else(|| mant.strip_prefix('+'))
        .unwrap_or(mant);
    let (int_part, frac_part) = match mant.find('.') {
        Some(k) => (&mant[..k], &mant[k + 1..]),
        None => (mant, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let digits: String = int_part.chars().chain(frac_part.chars()).collect();
    let m = digits.trim_start_matches('0');
    if m.is_empty() {
        return Some((String::new(), 0)); // 值恰为 0
    }
    Some((m.to_string(), exp.saturating_sub(frac_part.len() as i64)))
}

/// Float 词元文本是否超出 openGauss 数值字面量词法域（十六轮④实测）：
/// - 科学计数指数 |e| > 1000 → `invalid input syntax for type numeric`
///   （`1.0e±1001` 拒、`1.0e±1000` 收，尾数位数不影响判定）；
/// - 小数位（dscale）> 16383 → `value overflows numeric format`。
///
/// 指数超出 i64 可解析范围同样必超界。
pub(super) fn float_token_out_of_range(s: &str) -> bool {
    let mant = match s.find(['e', 'E']) {
        Some(k) => {
            let exp = &s[k + 1..];
            match exp.parse::<i64>() {
                Ok(e) if e.unsigned_abs() <= 1000 => &s[..k],
                _ => return true,
            }
        }
        None => s,
    };
    mant.rsplit_once('.').map_or(0, |(_, f)| f.len()) > 16_383
}

/// 操作数文本内是否含超出上述词法域的 Float 词元——改写层据此显式
/// BIZ-0136（参照侧是语法/溢出错误），不静默按零值或原生路径放行。
pub(super) fn has_out_of_range_float(text: &str) -> bool {
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return false; // 词法失败交内核/上层
    };
    toks.iter()
        .any(|t| matches!(&t.token, Token::Float(s) if float_token_out_of_range(s)))
}

/// `M × 10^e` 与 `coef × 10^t` 的大小比较（M 无前导零、非空）。
/// 阈值 `coef×10^d` 共 d+1 位数字：d ≥ M 位数时阈值必更长 → Less；
/// 否则只在 d < M 长度时物化阈值串（d 以输入长度为界，不会失控）。
/// 十六轮阻断③：旧实现 `d > 10_000` 无条件 Less——但 M 本身可有任意
/// 多位尾数（`0.`+10002 个 9 `::INTEGER` 参照舍入为 1），把"缩放差
/// 很大"误等同"值小于阈值"。
fn cmp_scaled_int(m: &str, e: i64, coef: u8, t: i64) -> Ordering {
    let d = t.saturating_sub(e);
    if d < 0 {
        // coef×10^d < 1 ≤ M → M 更大
        return Ordering::Greater;
    }
    if d >= m.len() as i64 {
        // 阈值 d+1 位 > M 的 m.len() 位 → M 必小于阈值
        return Ordering::Less;
    }
    let threshold = format!("{}{}", coef, "0".repeat(d as usize));
    m.len()
        .cmp(&threshold.len())
        .then_with(|| m.cmp(&threshold))
}

/// 按 s 位小数"四舍五入、半数远离零"判零：Zero ⟺ |v| < 0.5×10^-s
/// （恰等于边界时舍入结果非零）。M 空串（值恰为 0）→ Zero。
fn round_zero_class(mantissa: &str, exp10: i64, scale: i64) -> LitClass {
    if mantissa.is_empty() {
        return LitClass::Zero;
    }
    match cmp_scaled_int(mantissa, exp10, 5, (-scale).saturating_sub(1)) {
        Ordering::Less => LitClass::Zero,
        _ => LitClass::NonZero,
    }
}

/// 浮点族 cast 保值判定：值恰为 0 → Zero；|v| ≥ 类型最小正规数保守界
/// → NonZero；可能下溢为 0（如 `1e-50::REAL`）→ Other 无法证明。
fn float_cast_class(mantissa: &str, exp10: i64, is_double: bool) -> LitClass {
    if mantissa.is_empty() {
        return LitClass::Zero;
    }
    // |v| ≥ 1×10^-37（REAL/FLOAT）或 1×10^-300（DOUBLE）才可证 NonZero
    let bound_exp = if is_double { -300 } else { -37 };
    match cmp_scaled_int(mantissa, exp10, 1, bound_exp) {
        Ordering::Less => LitClass::Other,
        _ => LitClass::NonZero,
    }
}
