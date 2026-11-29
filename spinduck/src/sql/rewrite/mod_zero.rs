//! `[patterns] mod_zero_returns_dividend`：A 模式 `MOD(n, 0) = n`（Oracle 语义）。
//!
//! openGauss 5.0.0（A 模式）实测：`7 % 0` = 7、`7.5 % 0` = 7.5、`-7 % 0` = -7、
//! `0 % 0` = 0、`mod(7,0)` = 7、`mod(0,0)` = 0、PL `n := 7 % 0` = 7 无异常；
//! `7 % NULL` = NULL。DuckDB（项目内核）的 `%` / `mod()` 零除得 NULL，不改写即
//! 静默分歧。改写为操作数绑定的零模守卫：每层
//! `(SELECT CASE WHEN b = 0 THEN a ELSE a % b END FROM (SELECT a, b) t)`，
//! 操作数只出现一次——零模返回被除数，非零走内核 `%`；`b = NULL` 时 CASE
//! 条件非真 → ELSE 分支得 NULL，NULL 传播保持。BIZ-0124 只保留给 `/ 0`
//! （PL `/` 除零仍报错，V58 口径不变）。
//!
//! 改写产物**不含 `mod(` 调用**（ELSE 用 `%` 运算符）：`rewrite_sql` 在
//! patterns 之后还跑 `apply_ast_transforms`（MOD 是其变换名之一），产物含
//! `mod(` 会让 innermost 查找永不收敛——这是首版实现的实测挂死（V59.1）。
//!
//! 覆盖两条通道：
//! - 静态 SQL 语句文本（`apply_text_patterns`）：`a % b` 与 `mod(a, b)`；
//! - PL FuncCall/SqlFn 的 prepared 标量 SQL（`SELECT mod($p0, $p1)`，经
//!   `apply_ast_transforms` 的 MOD 分支）。
//!
//! PL 表达式求值（`eval_bin` → `numeric.rs`）不走文本通道，已在求值器单独对齐。
//!
//! 只做**局部文本替换**（concat 先例）：除被改写的表达式外与原文逐字节相同；
//! 递归只进入严格更小的子文本（函数实参/括号组/CASE 体），保证终止。

use crate::error::EngineError;
use ogsql_parser::token::tokenizer::Tokenizer;
use ogsql_parser::token::{Token, TokenWithSpan};

use super::concat::{can_end_operand, match_paren, maybe_typecast, primary_end, slice, splice};

mod operand;

use operand::extend_postfix;
pub(crate) use operand::{
    literal_class, operand_unsafe, typemod_legal_in_text, typemod_legal_in_tokens, LitClass,
};

/// 文本内 `%` 中缀与 `mod(a, b)` 调用 → 零模守卫形态；无法识别操作数形态时保持原文。
///
/// 聚合/窗口/子查询操作数（V61 三轮复审阻断）：不能移入无 FROM 派生表
/// （会脱离外层行/组上下文——`COUNT(*)` 变派生表单行计数、基数改变、
/// 窗口函数进派生表语法错误）。此类操作数按除数可证明性分流：
/// - 除数为字面量 `0` → 整式退化为被除数（`MOD(n,0)=n` 精确语义）；
/// - 除数为非零数值/NULL 字面量 → 不改写走内核原生 `%`（b≠0 时两口径一致，
///   NULL 除数两侧皆得 NULL）；
/// - 其余（变量/表达式/不可判定）→ 显式 BIZ-0136 拒绝，不静默产生分歧。
pub fn rewrite_mod_zero(text: &str) -> Result<String, EngineError> {
    rewrite_mod_zero_mode(text, false)
}

/// `spec=true`：窗口/聚合后缀规约（OVER/FILTER/WITHIN GROUP 括号组）内部——
/// 这里不能进派生表，`%`/`mod()` 只按除数字面量可证明性做**纯文本**处理：
/// 字面量 0 内联折叠（`a % 0` → `a`，任何上下文合法）、非零/NULL 字面量
/// 原生保留、变量/表达式除数显式 BIZ-0136（五轮复审阻断）。
fn rewrite_mod_zero_mode(text: &str, spec: bool) -> Result<String, EngineError> {
    let lower = text.to_ascii_lowercase();
    if !lower.contains('%') && !lower.contains("mod") {
        return Ok(text.to_string());
    }
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return Ok(text.to_string());
    };
    let spans = mod_spans(text, &toks, spec)?;
    if spans.is_empty() {
        return Ok(text.to_string());
    }
    Ok(splice(text, &spans))
}

/// 一条替换区间：(起, 止, 替换文本)，与 concat 的 Span 同构。
type Span = (usize, usize, String);

fn is_mod_ident(t: &Token) -> bool {
    matches!(t, Token::Ident(s) if s.eq_ignore_ascii_case("mod"))
}

fn is_percent(tws: Option<&TokenWithSpan>) -> bool {
    matches!(tws.map(|t| &t.token), Some(Token::Percent))
}

fn is_lparen(tws: Option<&TokenWithSpan>) -> bool {
    matches!(tws.map(|t| &t.token), Some(Token::LParen))
}

/// 扫描词元流，收集全部改写区间（按起点递增、互不重叠）。
fn mod_spans(text: &str, toks: &[TokenWithSpan], spec: bool) -> Result<Vec<Span>, EngineError> {
    let mut out: Vec<Span> = Vec::new();
    let mut i = 0usize;
    while i < toks.len() {
        // 二元 `+/-`（前一个词元是操作数结尾）：`%` 比算术运算绑得更紧，
        // 折叠区只可能是紧随其后的紧子表达式——跳过运算符继续扫，否则会把
        // `1 + (…) % 1000` 的左操作数误认成一元 `+ (…)`（FR.q3 首跑实测）
        if is_binary_plus_or_minus(text, toks, i) {
            i += 1;
            continue;
        }
        // `mod(` 函数调用：恰好两个实参 → 零守卫 CASE
        if is_mod_ident(&toks[i].token) && is_lparen(toks.get(i + 1)) {
            // 混合链（六轮复审阻断 1）：`mod(x, 2) % 0` 中 mod() 是完整
            // 左操作数、继续参与外层 % 链——直接命中 mod_call_span 会让
            // i 跳到闭括号之后，外层 % 漏改写静默走内核 NULL。后随 `%`
            // 时按链处理：operand_of 递归改写 mod 调用本体，unsafe/字面量
            // 分流对新链位置照常适用。
            // 七轮复审阻断 1：% 判定用**完整主元边界**——mod() 闭括号后的
            // `::TYPE` 类型后缀与聚合/窗口 postfix 仍属该操作数，
            // `mod(x,2)::int % 0` 的 % 同样成链（只看紧邻词元会漏改写）。
            if let Some(close) = match_paren(toks, i + 1) {
                let operand_end = maybe_typecast(text, toks, close)
                    .map(|t| extend_postfix(text, toks, t))
                    .unwrap_or(close);
                if is_percent(toks.get(operand_end)) {
                    if let Some(sp) = chain_span(text, toks, i, operand_end, spec)? {
                        out.push(sp.span);
                        i = sp.next;
                        continue;
                    }
                }
            }
            if let Some(sp) = mod_call_span(text, toks, i, spec)? {
                out.push(sp.span);
                i = sp.next;
                continue;
            }
        }
        let Some(raw_end) = primary_end(text, toks, i) else {
            i += 1;
            continue;
        };
        // OVER/FILTER/WITHIN GROUP 后缀属于操作数整体（V61）
        let first_end = extend_postfix(text, toks, raw_end);
        if is_percent(toks.get(first_end)) {
            if let Some(sp) = chain_span(text, toks, i, first_end, spec)? {
                out.push(sp.span);
                i = sp.next;
                continue;
            }
        }
        // 聚合后缀规约内容递归 spec 口径：% 0 内联折叠、非零/NULL 原生、
        // 变量除数 BIZ-0136（五轮复审阻断——规约内不能进派生表）。
        // 走链分支时后缀已含在操作数切片内，由 operand_of 的递归改写处理。
        if first_end > raw_end {
            let pf = (toks[raw_end].span.start, toks[first_end - 1].span.end);
            let pf_text = &text[pf.0..pf.1];
            let rewritten = rewrite_mod_zero_mode(pf_text, true)?;
            if rewritten != pf_text {
                out.push((pf.0, pf.1, rewritten));
            }
        }
        // 非链主元：包装形态（调用/括号组/CASE）内部还可能藏着 mod()/%，递归。
        // 替换保留外壳（abs( … ) 的 abs 与括号），只换内层文本；
        // 递归边界用未粘合的 raw_end（后缀括号不是调用实参）
        if raw_end >= i + 2 {
            let (head_end, tail_start) = if is_lparen(toks.get(i + 1)) {
                (toks[i + 2].span.start, toks[raw_end - 1].span.start)
            } else {
                (toks[i + 1].span.start, toks[raw_end - 1].span.start)
            };
            if head_end < tail_start {
                let inner = &text[head_end..tail_start];
                if needs_rewrite(inner) {
                    let rewritten = rewrite_mod_zero_mode(inner, spec)?;
                    if rewritten != inner {
                        let new_text = format!(
                            "{}{}{}",
                            &text[toks[i].span.start..head_end],
                            rewritten,
                            &text[tail_start..toks[raw_end - 1].span.end]
                        );
                        out.push((toks[i].span.start, toks[raw_end - 1].span.end, new_text));
                    }
                }
            }
        }
        i = first_end;
    }
    Ok(out)
}

/// 二元 `+/-`：词元是 Plus/Minus 且前一非注释词元能结尾一个操作数
/// （一元场景的前一词元必然是运算符/分隔符/左括号/行首/子句关键字）。
/// 七轮复审阻断 2：结尾判定复用主元边界口径 `can_end_operand`——
/// `'10000'::INTEGER - …` 的 typecast 类型词是 Keyword，旧手工枚举
/// （Ident/QuotedIdent/Integer/Float/RParen）漏认 → 二元 - 误判一元、
/// 被 primary_end 从 `-` 起吞成 % 左操作数 → 产物缺运算符 KERNEL-0010；
/// 参数（Param/JdbcParam/…）等可结束表达式词元同口径补全。
fn is_binary_plus_or_minus(text: &str, toks: &[TokenWithSpan], i: usize) -> bool {
    if !matches!(toks[i].token, Token::Plus | Token::Minus) {
        return false;
    }
    for t in toks[..i].iter().rev() {
        match &t.token {
            Token::Comment(_) | Token::Hint(_) => continue,
            _ => return can_end_operand(text, t),
        }
    }
    false
}

/// mod_spans 的扫描游标：替换区间 + 下一个扫描位置。
struct ScanHit {
    span: Span,
    next: usize,
}

fn needs_rewrite(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains('%') || lower.contains("mod")
}

/// fold 的单个操作数：改写后文本 + unsafe 判定（在**改写前**原文上判定——
/// 绑定形态自带 `(SELECT …)`，在改写产物上重判会把自身误标 unsafe）。
struct Operand {
    text: String,
    unsafe_ctx: bool,
}

/// 词元区间 [from, to) 的操作数：unsafe 判定走原文切片，文本走递归改写。
/// 实参/操作数文本严格小于全文（链与调用都需要后续词元），文本递归保证终止。
fn operand_of(
    text: &str,
    toks: &[TokenWithSpan],
    from: usize,
    to: usize,
    spec: bool,
) -> Result<Operand, EngineError> {
    let orig = slice(text, toks, from, to);
    // 十一轮复审：非法 typemod（不收参数组的类型带参、重复参数组、
    // 越界参数）在任何分流前显式拒绝——安全路径会把操作数原样嵌进
    // 绑定形态，DuckDB 对多数 typemod 不校验 → 与 openGauss 语法错误
    // 静默分歧。
    if !typemod_legal_in_text(&orig) {
        return Err(EngineError::business(
            136,
            "MOD zero-guard: illegal type modifier in operand",
        ));
    }
    let unsafe_ctx = operand_unsafe(&orig);
    Ok(Operand {
        text: rewrite_mod_zero_mode(orig.trim(), spec)?,
        unsafe_ctx,
    })
}

/// `mod(` 调用：顶层逗号拆出恰好两个实参才改写（否则保持原文交内核/报错）。
fn mod_call_span(
    text: &str,
    toks: &[TokenWithSpan],
    i: usize,
    spec: bool,
) -> Result<Option<ScanHit>, EngineError> {
    let Some(close) = match_paren(toks, i + 1) else {
        return Ok(None);
    };
    let args = split_top_level_commas(toks, i + 2, close - 1);
    if args.len() != 2 {
        return Ok(None);
    }
    let a = operand_of(text, toks, args[0].0, args[0].1, spec)?;
    let b = operand_of(text, toks, args[1].0, args[1].1, spec)?;
    Ok(Some(ScanHit {
        span: (
            toks[i].span.start,
            toks[close - 1].span.end,
            fold(&[a, b], spec)?,
        ),
        next: close,
    }))
}

/// `%` 中缀链（左结合）：`a % b % c` 折成嵌套守卫。
fn chain_span(
    text: &str,
    toks: &[TokenWithSpan],
    first: usize,
    first_end: usize,
    spec: bool,
) -> Result<Option<ScanHit>, EngineError> {
    let mut operands = vec![operand_of(text, toks, first, first_end, spec)?];
    let mut op_at = first_end;
    let mut cursor = first_end;
    while let Some(raw) = primary_end(text, toks, op_at + 1) {
        let next = extend_postfix(text, toks, raw);
        operands.push(operand_of(text, toks, op_at + 1, next, spec)?);
        cursor = next;
        if !is_percent(toks.get(next)) {
            break;
        }
        op_at = next;
    }
    if operands.len() < 2 {
        return Ok(None);
    }
    Ok(Some(ScanHit {
        span: (
            toks[first].span.start,
            toks[cursor - 1].span.end,
            fold(&operands, spec)?,
        ),
        next: cursor,
    }))
}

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
fn fold(operands: &[Operand], spec: bool) -> Result<String, EngineError> {
    if spec {
        return fold_in_spec(operands);
    }
    let mut acc = operands[0].text.clone();
    let mut acc_unsafe = operands[0].unsafe_ctx;
    for op in &operands[1..] {
        if acc_unsafe || op.unsafe_ctx {
            acc = match literal_class(&op.text) {
                LitClass::Zero => acc,
                LitClass::NonZero | LitClass::Null => format!("{acc} % {}", op.text),
                LitClass::Other => {
                    return Err(EngineError::business(
                        136,
                        "MOD zero-guard: aggregate/window/subquery operand \
                         with non-literal divisor",
                    ));
                }
            };
        } else {
            acc = format!(
                "(SELECT CASE WHEN __sp_mod_b = 0 THEN __sp_mod_a \
                 ELSE __sp_mod_a % __sp_mod_b END \
                 FROM (SELECT {acc} AS __sp_mod_a, {} AS __sp_mod_b) AS __sp_mod_t)",
                op.text
            );
        }
        acc_unsafe |= op.unsafe_ctx;
    }
    Ok(acc)
}

/// 规约（spec）模式折叠：操作数不动位置，永不进派生表——只按除数
/// 字面量可证明性做纯文本处理。`a % 0` → `a`（MOD(n,0)=n 精确）；
/// 非零/NULL 字面量保留内核原生 `%`（两口径一致）；变量/表达式除数
/// 无法证明 ≠0 → BIZ-0136，不静默回落内核 NULL 语义（五轮复审阻断）。
fn fold_in_spec(operands: &[Operand]) -> Result<String, EngineError> {
    let mut acc = operands[0].text.clone();
    for op in &operands[1..] {
        acc = match literal_class(&op.text) {
            LitClass::Zero => acc,
            LitClass::NonZero | LitClass::Null => format!("{acc} % {}", op.text),
            LitClass::Other => {
                return Err(EngineError::business(
                    136,
                    "MOD zero-guard: non-literal divisor inside window/aggregate \
                     spec (derived-table binding unavailable)",
                ));
            }
        };
    }
    Ok(acc)
}

/// 拆 `[from, to)` 内顶层逗号分隔的实参词元区间（括号深度计）。
fn split_top_level_commas(toks: &[TokenWithSpan], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut depth = 0usize;
    let mut start = from;
    let mut i = from;
    while i < to {
        match toks[i].token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                out.push((start, i));
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < to {
        out.push((start, to));
    }
    out
}

#[cfg(test)]
mod tests;
