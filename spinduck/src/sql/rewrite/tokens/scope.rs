//! SQL 名字守卫共享词法工具：括号帧、限定名链扫描、词元前瞻。
//! 由 [`super::name_collect`]（第一遍别名收集）与
//! [`super::name_guard`]（第二遍位置保护）共用，保证两遍口径一致。

use ogsql_parser::token::{Token, TokenWithSpan};
use std::collections::{BTreeMap, BTreeSet};

/// 括号帧：查询/表达式域标记 + 进入括号前的 FROM 状态快照（`)` 时回卷）。
/// 派生表子查询 `(SELECT … WHERE x = $v_p)` 必须**正常扫描**——组内 PL
/// 变量仍要替换；快照回卷保证内层 WHERE/ORDER 等子句状态不泄漏到外层
/// （`FROM (sub) x, t2` 的逗号分隔表因子依赖外层 in_from）。
pub(super) struct ParenFrame {
    /// 组内是查询（SELECT/WITH 开头）：组内 FROM 算子句
    pub(super) query: bool,
    /// 查询帧的作用域 id（非查询帧为 0；查询帧自 1 起递增）。
    /// 别名按帧 id 记录可见范围：定义块 + 祖先查询块可见，内层定义
    /// 不泄漏到外层兄弟/父块（V60 六轮复审阻断 2）。
    pub(super) qid: u64,
    pub(super) in_from: bool,
    pub(super) expect_table: bool,
    pub(super) alias_armed: bool,
}

/// `(` 是否开启**查询域**（组内首个有效词元是 SELECT/WITH）：决定组内的
/// FROM 是否算查询子句 FROM。表达式括号（函数实参/算术组）内的 FROM 属于
/// `EXTRACT(… FROM …)`、`SUBSTRING(… FROM …)`、`TRIM(… FROM …)`、
/// `OVERLAY(… FROM …)` 等函数语法，不是子句。
pub(super) fn lparen_opens_query(tokens: &[TokenWithSpan], sql_text: &str, i: usize) -> bool {
    for t in tokens[i + 1..].iter() {
        match &t.token {
            Token::Comment(_) | Token::Hint(_) => continue,
            Token::Keyword(_) => {
                let w = &sql_text[t.span.start..t.span.end];
                return w.eq_ignore_ascii_case("SELECT") || w.eq_ignore_ascii_case("WITH");
            }
            _ => return false,
        }
    }
    false
}

/// `FROM` 是否为 `IS [NOT] DISTINCT FROM` 运算符：前一有效词元是 DISTINCT。
/// 该 FROM 后随操作数（常带括号），误当子句 FROM 会让 `expect_table`
/// 把整个 `(expr)` 当子查询组跳过、组内 PL 变量失去替换（fn-site
/// `IS NOT DISTINCT FROM (vk)` 绑定失败回归）。
pub(super) fn from_is_distinct_operator(
    tokens: &[TokenWithSpan],
    sql_text: &str,
    i: usize,
) -> bool {
    prev_word_is(tokens, sql_text, i, "DISTINCT")
}

/// `i`（INTO 目标/表名）之后是否紧跟 INSERT 列清单 `(`：允许限定名后缀
/// `.ident` 与注释/提示词元穿插，其余词元一律否决。
pub(super) fn next_is_into_col_paren(tokens: &[TokenWithSpan], i: usize) -> bool {
    let mut j = i + 1;
    while let Some(t) = tokens.get(j) {
        match &t.token {
            Token::Comment(_) | Token::Hint(_) => j += 1,
            Token::Dot => {
                j += 1;
                match tokens.get(j).map(|t| &t.token) {
                    Some(Token::Ident(_)) | Some(Token::QuotedIdent(_)) => j += 1,
                    _ => return false,
                }
            }
            Token::LParen => return true,
            _ => return false,
        }
    }
    false
}

/// 限定名右段词元（`main.item` 的 item；与 concat 口径一致，右段可为
/// 关键字——`d.name`/`t.type` 在词法层是 Keyword）。
fn is_qualified_name_part(tws: Option<&TokenWithSpan>) -> bool {
    matches!(
        tws.map(|t| &t.token),
        Some(Token::Ident(_) | Token::QuotedIdent(_) | Token::Keyword(_))
    )
}

/// `i`（表名首段）起的**完整限定名链** `name(.name)*` 的结束下标
/// （链后第一个词元；无 `.` 后缀时返回 `i + 1`）。注释/提示穿插跳过。
/// FROM/JOIN/UPDATE/INTO 的表名按整链扫描——`FROM main.item item` 的
/// 真别名在链尾，单 token 消费会让 Dot 清掉 alias_armed、别名漏收
/// （V60 六轮复审阻断 1：`item.` 前缀被替换成 `$v_item.`）。
pub(super) fn qualified_table_chain_end(tokens: &[TokenWithSpan], i: usize) -> usize {
    let mut j = i + 1;
    loop {
        let mut k = j;
        while matches!(
            tokens.get(k).map(|t| &t.token),
            Some(Token::Comment(_) | Token::Hint(_))
        ) {
            k += 1;
        }
        if !matches!(tokens.get(k).map(|t| &t.token), Some(Token::Dot)) {
            return j;
        }
        let mut m = k + 1;
        while matches!(
            tokens.get(m).map(|t| &t.token),
            Some(Token::Comment(_) | Token::Hint(_))
        ) {
            m += 1;
        }
        if !is_qualified_name_part(tokens.get(m)) {
            return j;
        }
        j = m + 1;
    }
}

/// 前一有效词元（跳过注释/提示）是否为指定单词（大小写不敏感）。
fn prev_word_is(tokens: &[TokenWithSpan], sql_text: &str, i: usize, word: &str) -> bool {
    for t in tokens[..i].iter().rev() {
        match &t.token {
            Token::Comment(_) | Token::Hint(_) => continue,
            Token::Keyword(_) | Token::Ident(_) | Token::QuotedIdent(_) => {
                return sql_text[t.span.start..t.span.end].eq_ignore_ascii_case(word);
            }
            _ => return false,
        }
    }
    false
}

/// 别名 → 定义处查询帧 id 集合（0 = 顶层，语句级可见；>0 = 该查询块
/// 及其后代块内可见）。内层子查询定义的别名不泄漏到外层（V60 六轮
/// 复审阻断 2：`(SELECT … FROM supplier s)` 的 s 曾整句抑制外层
/// 同名 PL 变量 → 外层 `s` 未替换、运行期 KERNEL-0010）。
pub(super) type AliasScopes = BTreeMap<String, BTreeSet<u64>>;
