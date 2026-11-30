//! `[patterns]` concat_null_as_empty：A 模式 `||` 的「NULL 视作空串」语义。
//!
//! openGauss 5.0.0（A 模式）实测 `SELECT 'A' || NULL` → `'A'`、`1 || 2` → `'12'`，
//! DuckDB 的 `||` 传播 NULL（语料 292 处 `||`，其中日志/错误串大量拼接可能为 NULL 的
//! OUT 参与量）。改写为内核 `concat(...)`：concat 忽略 NULL 参数，只要有一个非 NULL
//! 实参就得非 NULL 结果；**全 NULL 仍得 NULL**，与基线 `NULL || NULL = NULL` 一致
//! （形态断言 `string_concat` 实测，validation V21）。
//!
//! 只做**局部文本替换**（不回解析整句、不重排格式）：改写产物除被拼接的表达式外
//! 与原文逐字节相同，避免 `||` 高频形态下的格式漂移风险。

use ogsql_parser::token::tokenizer::Tokenizer;
use ogsql_parser::token::{Token, TokenWithSpan};

/// 文本内 `||` 拼接链 → `concat(...)`；无法识别操作数形态时保持原文。
pub fn rewrite_concat(text: &str) -> String {
    if !text.contains("||") {
        return text.to_string();
    }
    let Ok(toks) = Tokenizer::new(text).tokenize() else {
        return text.to_string();
    };
    let spans = chain_spans(text, &toks);
    if spans.is_empty() {
        return text.to_string();
    }
    splice(text, &spans)
}

/// 一条链的替换区间：(起, 止, 替换文本)。
type Span = (usize, usize, String);

fn chain_spans(text: &str, toks: &[TokenWithSpan]) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let mut i = 0usize;
    while i < toks.len() {
        let Some(first_end) = primary_end(text, toks, i) else {
            i += 1;
            continue;
        };
        if !is_concat(toks.get(first_end)) {
            // 只前进一步：主元**内部**（函数实参、括号组）还可能藏着另一条链
            i += 1;
            continue;
        }
        let (tail, operands) = collect_chain(text, toks, i, first_end);
        if operands.len() < 2 {
            i += 1;
            continue;
        }
        let args: Vec<String> = operands.iter().map(|o| rewrite_concat(o)).collect();
        out.push((
            toks[i].span.start,
            toks[tail - 1].span.end,
            format!("concat({})", args.join(", ")),
        ));
        i = tail;
    }
    out
}

/// 从首个操作数（起于 `first`，止于 `first_end`）向右收集 `||` 链。
/// 返回 (链尾后一下标, 操作数文本)；操作数无法识别时只带回已解析的部分。
fn collect_chain(
    text: &str,
    toks: &[TokenWithSpan],
    first: usize,
    first_end: usize,
) -> (usize, Vec<String>) {
    let mut operands = vec![slice(text, toks, first, first_end)];
    let mut op_at = first_end;
    let mut cursor = first_end;
    loop {
        let Some(next) = primary_end(text, toks, op_at + 1) else {
            return (cursor, operands);
        };
        operands.push(slice(text, toks, op_at + 1, next));
        cursor = next;
        if !is_concat(toks.get(next)) {
            return (cursor, operands);
        }
        op_at = next;
    }
}

pub(super) fn slice(text: &str, toks: &[TokenWithSpan], from: usize, to: usize) -> String {
    let start = toks[from].span.start;
    let end = toks.get(to - 1).map_or(text.len(), |t| t.span.end);
    text[start..end].to_string()
}

fn is_concat(tws: Option<&TokenWithSpan>) -> bool {
    match tws.map(|t| &t.token) {
        Some(Token::OpConcat) => true,
        Some(Token::Op(s)) => s == "||",
        _ => false,
    }
}

/// 关键字在原文里的大写文本（不依赖 Keyword 枚举的变体命名）。
pub(super) fn word(text: &str, tws: &TokenWithSpan) -> String {
    text[tws.span.start..tws.span.end].to_ascii_uppercase()
}

/// 从 `i` 起解析一个主元表达式，返回其后一个 token 下标；形态不认识则返回 None。
pub(super) fn primary_end(text: &str, toks: &[TokenWithSpan], i: usize) -> Option<usize> {
    let tws = toks.get(i)?;
    let j = match &tws.token {
        Token::Integer(_)
        | Token::Float(_)
        | Token::StringLiteral(_)
        | Token::NationalString(_)
        | Token::EscapeString(_)
        | Token::BitString(_)
        | Token::HexString(_)
        | Token::DollarString { .. }
        | Token::Param(_)
        | Token::JdbcParam
        | Token::MyBatisParam(_)
        | Token::MyBatisRawExpr(_)
        | Token::SetIdent(_) => i + 1,
        Token::Ident(_) | Token::QuotedIdent(_) => qualified_name(toks, i),
        Token::LParen => match_paren(toks, i)?,
        Token::Minus | Token::Plus => primary_end(text, toks, i + 1)?,
        Token::Keyword(_) => keyword_primary(text, toks, i)?,
        _ => return None,
    };
    // 十七轮④：数组下标后缀 `[i]`（可链式 `a[1][2]`）并入主元——
    // `(ARRAY[7])[1] % 0` 的 `[1]` 此前游离成独立词元，`% 0` 未被
    // 改写静默走内核 NULL。
    let mut j = maybe_typecast(text, toks, j)?;
    while matches!(toks.get(j).map(|t| &t.token), Some(Token::LBracket)) {
        j = match_bracket(toks, j)? + 1;
        j = maybe_typecast(text, toks, j)?;
    }
    Some(j)
}

/// `a.b.c` 限定名；紧跟 `(` 时为函数调用（含 `f(x)` 的括号配对）。
fn qualified_name(toks: &[TokenWithSpan], i: usize) -> usize {
    let mut j = i + 1;
    while matches!(toks.get(j).map(|t| &t.token), Some(Token::Dot))
        && matches!(
            toks.get(j + 1).map(|t| &t.token),
            // 限定名右段可以是关键字（`d.name`、`t.type` 在词法层是 Keyword）
            Some(Token::Ident(_) | Token::QuotedIdent(_) | Token::Star | Token::Keyword(_))
        )
    {
        j += 2;
    }
    if matches!(toks.get(j).map(|t| &t.token), Some(Token::LParen)) {
        return match_paren(toks, j).unwrap_or(j);
    }
    j
}

/// 主元位置上的关键字形态：常量、`CASE…END`、以及通用
/// **Keyword + `(` 调用形态**（六轮复审阻断 2：COALESCE 等 Keyword
/// 函数名不再枚举——漏认会让 `(` 实参组被当成独立主元、注入派生表
/// 产生非法 SQL）。排除集是子句/构造关键字：其后的 `(` 不是实参表
/// （`EXISTS (sub)`、`IN (…)`、`SELECT (…)`、窗口 `OVER (…)` 等）。
fn keyword_primary(text: &str, toks: &[TokenWithSpan], i: usize) -> Option<usize> {
    let w = word(text, &toks[i]);
    match w.as_str() {
        "NULL" | "TRUE" | "FALSE" => Some(i + 1),
        "CASE" => match_case_end(text, toks, i),
        w if KEYWORD_NON_CALL.contains(&w) => None,
        _ if matches!(toks.get(i + 1).map(|t| &t.token), Some(Token::LParen)) => {
            match_paren(toks, i + 1)
        }
        _ => None,
    }
}

/// Keyword + `(` 通用主元规则的排除集：子句/构造关键字——其后的 `(`
/// 不是函数实参表，按调用形态吞并会把子句边界/谓词构造误判为操作数。
const KEYWORD_NON_CALL: &[&str] = &[
    "SELECT",
    "WITH",
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "BY",
    "LIMIT",
    "OFFSET",
    "UNION",
    "MINUS",
    "INTERSECT",
    "EXCEPT",
    "SET",
    "VALUES",
    "INTO",
    "UPDATE",
    "DELETE",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "OUTER",
    "CROSS",
    "NATURAL",
    "LATERAL",
    "ON",
    "USING",
    "AS",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "FETCH",
    "FOR",
    "WINDOW",
    "PARTITION",
    "OVER",
    "FILTER",
    "WITHIN",
    "EXISTS",
    "IN",
    "IS",
    "BETWEEN",
    "LIKE",
    "ILIKE",
    "SIMILAR",
    "ESCAPE",
    "AND",
    "OR",
    "NOT",
    "DISTINCT",
    "ALL",
    "ANY",
    "SOME",
    "ASC",
    "DESC",
    "NULLS",
    "FIRST",
    "LAST",
    "ROWS",
    "RANGE",
    "GROUPS",
    "UNBOUNDED",
    "PRECEDING",
    "FOLLOWING",
    "CURRENT",
    "EXCLUDE",
    "TIES",
    "OTHERS",
    "BOTH",
    "LEADING",
    "TRAILING",
    "COLLATE",
    "AT",
    "ZONE",
    "RETURNING",
    "CONNECT",
    "START",
    "INTERVAL",
];

/// 多词类型名的续词判定：只在 (前词, 候选词) 命中已知组合时消费——
/// `DOUBLE PRECISION`/`CHARACTER VARYING`/`NATIONAL CHARACTER
/// [VARYING]`/`TIMESTAMP|TIME [WITH|WITHOUT] TIME [ZONE]`。
/// `a::int FROM`/`a::int alias` 的后续词元不在表内，不误吞
/// （V61 八轮复审阻断 2：`1::DOUBLE PRECISION % 0` 的 PRECISION 曾留在
/// 主元边界外 → 外层 `% 0` 漏改写静默 NULL）。
fn type_word_continues(prev: &str, cand: &str) -> bool {
    matches!(
        (prev, cand),
        ("DOUBLE", "PRECISION")
            | ("CHARACTER", "VARYING")
            | ("CHAR", "VARYING")
            | ("NATIONAL", "CHARACTER" | "CHAR")
            | ("TIMESTAMP", "WITH" | "WITHOUT")
            | ("TIME", "WITH" | "WITHOUT" | "ZONE")
            | ("WITH", "TIME")
            | ("WITHOUT", "TIME")
    )
}

/// `::` 类型后缀的解析结果：结束下标 + 归一化类型名 + 可选参数组。
pub(super) struct TypeSuffix {
    /// 类型名（含参数组）后的第一个词元下标
    pub end: usize,
    /// 归一化大写类型名（多词以空格连接，如 `DOUBLE PRECISION`）
    pub name: String,
    /// `(p[,s…])` 参数组：None = 无参数组；Some(vec) = 参数组存在，
    /// vec 为全部整数字面量参数（空 vec = 空组/含非整数参数——畸形，
    /// 合法性判定一律按非法处理，见 mod_zero 的 typemod_legal）。
    pub params: Option<Vec<i64>>,
}

/// `j`（`::` 之后）起的类型名：`name[(p[,s])]`——首词必须是名字
/// 词元，续词按 `type_word_continues` 已知组合，参数组为括号配对。
/// 返回 None = 不是合法类型名（调用方按原文边界处理）。
pub(super) fn type_suffix_at(
    text: &str,
    toks: &[TokenWithSpan],
    mut j: usize,
) -> Option<TypeSuffix> {
    let mut words = Vec::new();
    let mut params = None;
    match toks.get(j).map(|t| &t.token) {
        Some(Token::Ident(_) | Token::QuotedIdent(_) | Token::Keyword(_)) => {
            words.push(word(text, &toks[j]));
            j += 1;
        }
        _ => return None,
    }
    loop {
        match toks.get(j).map(|t| &t.token) {
            Some(Token::LParen) => {
                let close = match_paren(toks, j)?;
                // 重复参数组（`T(1)(2)`，非法形态）→ 毒化为空 vec，
                // 不让第二组"覆盖"第一组造成误分类
                params = Some(if params.is_some() {
                    Vec::new()
                } else {
                    type_params(toks, j, close)
                });
                j = close;
            }
            Some(Token::Ident(_) | Token::QuotedIdent(_) | Token::Keyword(_)) => {
                let w = word(text, &toks[j]);
                if type_word_continues(words.last().map(String::as_str).unwrap_or(""), &w) {
                    words.push(w);
                    j += 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    Some(TypeSuffix {
        end: j,
        name: words.join(" "),
        params,
    })
}

/// `(p[,s…])` 参数组的整数字面量序列：`decimal(10,2)` → `[10, 2]`、
/// `decimal(10)` → `[10]`。空组、含非整数/非常量参数、悬空逗号等
/// 畸形形态 → 空 vec（调用方按"参数组存在但不可证"处理）。
fn type_params(toks: &[TokenWithSpan], open: usize, close: usize) -> Vec<i64> {
    let mut out = Vec::new();
    let mut expect_int = true;
    for t in toks
        .iter()
        .take(close.saturating_sub(1))
        .skip(open + 1)
        .map(|t| &t.token)
    {
        if matches!(t, Token::Comment(_) | Token::Hint(_)) {
            continue;
        }
        match t {
            Token::Integer(v) if expect_int => {
                out.push(*v);
                expect_int = false;
            }
            Token::Comma if !expect_int => expect_int = true,
            _ => return Vec::new(),
        }
    }
    if expect_int && !out.is_empty() {
        return Vec::new(); // 尾逗号
    }
    out
}

/// `::type` 后缀（如 `x::varchar`、`x::decimal(18,2)`、`x::double precision`）
/// 并入主元；多词类型名整体消费（见 `type_suffix_at`）。
pub(super) fn maybe_typecast(text: &str, toks: &[TokenWithSpan], mut j: usize) -> Option<usize> {
    while matches!(toks.get(j).map(|t| &t.token), Some(Token::Typecast)) {
        j = type_suffix_at(text, toks, j + 1)?.end;
    }
    Some(j)
}

/// 词元是否可能**结尾一个操作数**（一元/二元 `+/-` 判定用，V61 七轮
/// 阻断 2）。非 Keyword 词元与 `primary_end` 可产出的结尾词元同口径：
/// 字面量/参数/标识符/右括号/右中括号能结尾；运算符/分隔符/左括号/
/// Star（`a *` 是乘号不是 `t.*` 结尾）/Eof/注释不能。
/// Keyword 按词判定：子句/构造关键字（`KEYWORD_NON_CALL` 同族）不能
/// 结尾；typecast 类型名（INTEGER/VARCHAR/…）、NULL/TRUE/FALSE、
/// CASE…END 的 END 可以——`'10000'::INTEGER - …` 的类型词是 Keyword，
/// 旧手工枚举漏认会把二元 `-` 误判一元吞进 % 左操作数（产物缺运算符
/// → KERNEL-0010）；`SELECT -7 % 3` 的 SELECT 则必须仍判一元。
pub(super) fn can_end_operand(text: &str, tws: &TokenWithSpan) -> bool {
    if let Token::Keyword(_) = &tws.token {
        let w = word(text, tws);
        return w == "END" || !KEYWORD_NON_CALL.contains(&w.as_str());
    }
    !matches!(
        &tws.token,
        Token::Eof
            | Token::Op(_)
            | Token::OpLe
            | Token::OpNe
            | Token::OpShiftL
            | Token::OpGe
            | Token::OpShiftR
            | Token::OpArrow
            | Token::OpJsonArrow
            | Token::OpNe2
            | Token::OpDblBang
            | Token::OpConcat
            | Token::Typecast
            | Token::DotDot
            | Token::ColonEquals
            | Token::ParamEquals
            | Token::PlusJoin
            | Token::LParen
            | Token::LBracket
            | Token::Comma
            | Token::Semicolon
            | Token::Colon
            | Token::Dot
            | Token::Plus
            | Token::Minus
            | Token::Star
            | Token::Slash
            | Token::Percent
            | Token::Caret
            | Token::Lt
            | Token::Gt
            | Token::Eq
            | Token::At
            | Token::Comment(_)
            | Token::Hint(_)
    )
}

/// 括号配对：`open` 处为 `(`，返回匹配 `)` 的**后一个**下标。
pub(super) fn match_paren(toks: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut k = open;
    while k < toks.len() {
        match toks[k].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(k + 1);
                }
            }
            _ => {}
        }
        k += 1;
    }
    None
}

/// 中括号配对：`open` 处为 `[`，返回匹配 `]` 的**后一个**下标。
fn match_bracket(toks: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut k = open;
    while k < toks.len() {
        match toks[k].token {
            Token::LBracket => depth += 1,
            Token::RBracket => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
        k += 1;
    }
    None
}

/// `CASE … END`：按 CASE/END 计数配对，返回 END 后一个下标。
fn match_case_end(text: &str, toks: &[TokenWithSpan], start: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (k, tok) in toks.iter().enumerate().skip(start) {
        match word(text, tok).as_str() {
            "CASE" => depth += 1,
            "END" => {
                depth -= 1;
                if depth <= 0 {
                    return Some(k + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// 原文切片替换（与 `patterns.rs` 同口径；区间须升序不重叠）。
pub(super) fn splice(text: &str, spans: &[Span]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (s, e, rep) in spans {
        out.push_str(&text[cursor..*s]);
        out.push_str(rep);
        cursor = *e;
    }
    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_rewrite_concat_of_column_and_literal_to_concat_call() {
        assert_eq!(
            rewrite_concat("SELECT 'A' || s FROM t_form WHERE id = 3"),
            "SELECT concat('A', s) FROM t_form WHERE id = 3"
        );
    }

    #[test]
    fn should_fold_multi_operand_chain_into_single_concat() {
        assert_eq!(
            rewrite_concat("SELECT 'rows=' || n || ',amt=' || s FROM t"),
            "SELECT concat('rows=', n, ',amt=', s) FROM t"
        );
    }

    #[test]
    fn should_not_touch_concat_inside_string_literal() {
        assert_eq!(
            rewrite_concat("SELECT 'a||b' FROM t WHERE s = 'x||y'"),
            "SELECT 'a||b' FROM t WHERE s = 'x||y'"
        );
    }

    #[test]
    fn should_include_parenthesised_and_qualified_and_call_operands() {
        assert_eq!(
            rewrite_concat("SELECT (a + 1) || f(x, y) || d.name FROM t"),
            "SELECT concat((a + 1), f(x, y), d.name) FROM t"
        );
    }

    #[test]
    fn should_stop_operand_at_comparison_boundary() {
        assert_eq!(
            rewrite_concat("SELECT a || 'x' = 'ab' FROM t WHERE s || 'z' = 'q'"),
            "SELECT concat(a, 'x') = 'ab' FROM t WHERE concat(s, 'z') = 'q'"
        );
    }

    #[test]
    fn should_rewrite_concat_nested_inside_call_arguments() {
        assert_eq!(
            rewrite_concat("SELECT SUBSTR(a || b, 1, 2) FROM t"),
            "SELECT SUBSTR(concat(a, b), 1, 2) FROM t"
        );
    }

    #[test]
    fn should_keep_text_when_operand_is_unparsable() {
        // 链尾缺失操作数（截断文本）：不改写，交给内核给出明确错误
        assert_eq!(rewrite_concat("SELECT a ||"), "SELECT a ||");
        assert_eq!(rewrite_concat("SELECT 1 FROM t"), "SELECT 1 FROM t");
    }

    #[test]
    fn should_handle_case_when_and_loop_log_form() {
        assert_eq!(
            rewrite_concat("UPDATE t SET msg = '组合申购赎回ETF子过程调用错误:' || p_o_succeed"),
            "UPDATE t SET msg = concat('组合申购赎回ETF子过程调用错误:', p_o_succeed)"
        );
    }

    #[test]
    fn should_consume_national_char_multiword_type_suffix() {
        // 十六轮⑥：`NATIONAL CHAR` 多词类型名整体消费——旧实现只认
        // NATIONAL CHARACTER，`CHAR` 留在主元边界外把链拆断
        // （`'A' || '1'::NATIONAL CHAR || 'B'` 参照 A1B）。
        assert_eq!(
            rewrite_concat("SELECT 'A' || '1'::NATIONAL CHAR || 'B'"),
            "SELECT concat('A', '1'::NATIONAL CHAR, 'B')"
        );
        assert_eq!(
            rewrite_concat("SELECT 'A' || '1'::NATIONAL CHAR VARYING || 'B'"),
            "SELECT concat('A', '1'::NATIONAL CHAR VARYING, 'B')"
        );
    }

    #[test]
    fn should_fold_numeric_concat_operands_into_concat() {
        assert_eq!(
            rewrite_concat("SELECT 1 || 2 FROM t"),
            "SELECT concat(1, 2) FROM t"
        );
    }
}

#[cfg(test)]
mod keyword_primary_tests {
    use super::*;

    #[test]
    fn should_treat_keyword_call_as_concat_operand() {
        // Keyword+LParen 通用主元：COALESCE 等 Keyword 函数名不再枚举
        assert_eq!(
            rewrite_concat("SELECT coalesce(a, b) || 'x' FROM t"),
            "SELECT concat(coalesce(a, b), 'x') FROM t"
        );
    }
}
