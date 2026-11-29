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
    /// 进入括号前的 QueryScope 栈深：`)` 时 truncate 回卷（弹出帧内
    /// 开出的全部查询项——UNION 兄弟替换/pop 语义由 QueryScope 维护）
    pub(super) qdepth: usize,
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

/// 别名 → 定义处查询项 id 集合（0 = 非查询语句的 FROM 域，恒可见；
/// 正数 = 该查询项及其后代块内可见）。内层子查询定义的别名不泄漏到外层
/// （V60 六轮复审阻断 2：`(SELECT … FROM supplier s)` 的 s 曾整句抑制
/// 外层同名 PL 变量 → 外层 `s` 未替换、运行期 KERNEL-0010）。
pub(super) type AliasScopes = BTreeMap<String, BTreeSet<u64>>;

/// 栈内查询项条目：`ended` = 已被 LIMIT/OFFSET/FETCH 终止——其别名对
/// 后续词元不可见，但条目保留占位：同一查询的 OFFSET/FETCH 不得再
/// 重复结束父项（`LIMIT 1 OFFSET 2`、`OFFSET n ROWS FETCH NEXT m
/// ROWS ONLY` 是合法连写；盲 pop 会把外层查询项弹掉）。
struct TermEntry {
    qid: u64,
    ended: bool,
}

/// 查询块作用域机：活动查询项（term）qid 栈 + 集合操作兄弟待决。
///
/// 可见性不变式（V60 七轮复审）：别名在**定义查询项 + 嵌套祖先项**
/// 可见；以下互不可见——
/// - `UNION`/`MINUS`/`INTERSECT`/`EXCEPT` 的兄弟分支（七轮阻断 1：
///   `… FROM supplier s UNION ALL SELECT s FROM sys_dummy` 的 s 曾被
///   兄弟分支别名抑制 → 外层 PL 变量 s 未替换、KERNEL-0010，参照 1,9）；
/// - CTE 体与主查询等文本后继块（七轮阻断 2：`WITH c AS (…) SELECT …
///   FROM c, supplier2 s` 的 CTE 体内 s 曾被主查询别名抑制）。
///
/// 查询项 = SELECT/WITH 开启的查询块；`(` 查询帧本身不压栈（其内容
/// 由内部 SELECT/WITH 各自开项），帧经 `qdepth` 截断回卷。
#[derive(Default)]
pub(super) struct QueryScope {
    /// 查询项 qid 栈（栈顶 = 最内层项；别名可见范围 = 未 ended 项）
    stack: Vec<TermEntry>,
    next_qid: u64,
    /// 集合操作后待决：下一个 SELECT/WITH 开启兄弟块（弹旧项再压新项）
    pending_sibling: bool,
}

impl QueryScope {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 当前最内层查询项 qid；无活动项（UPDATE/DELETE 等非 SELECT 语句的
    /// FROM 域）= 0（`AliasScopes` 的 0 作用域恒可见，保持旧口径）。
    pub(super) fn current(&self) -> u64 {
        self.stack.last().map(|e| e.qid).unwrap_or(0)
    }

    /// 别名作用域集合在当前位置是否可见：0 恒可见；否则 qid 须在当前
    /// 未结束查询项的祖先栈内（相关子查询引用祖先别名保持；内层定义
    /// 不外泄；已 ended 项的别名对终止子句之后词元不可见）。
    pub(super) fn visible(&self, scopes: &BTreeSet<u64>) -> bool {
        scopes
            .iter()
            .any(|&q| q == 0 || self.stack.iter().any(|e| !e.ended && e.qid == q))
    }

    /// 查询级关键字处置（仅查询域调用）：SELECT/WITH 开启新查询项；
    /// UNION/MINUS/INTERSECT/EXCEPT 置兄弟待决；VALUES/TABLE 与
    /// SELECT 同口径开新查询项——集合操作的 VALUES/TABLE 兄弟分支
    /// 消费待决弹出现行项再压新项（九轮阻断：
    /// `… FROM supplier s UNION ALL VALUES(s) LIMIT s` 的 VALUES 分支
    /// 曾不切项 → 左支别名 s 遮蔽 PL 标量 → VALUES(s) 未替换、
    /// 运行期 KERNEL-0010）；LIMIT/OFFSET/FETCH 结束最内层查询项
    /// （八轮复审阻断：`… UNION ALL SELECT … FROM sys_dummy s LIMIT s`
    /// 的末位项别名 s 曾在外层 LIMIT 仍活跃 → PL 变量 s 未替换、
    /// KERNEL-0010，参照 result={1,2}）。ORDER BY 不在此列——
    /// 集合查询的 ORDER BY 仍处查询项内，该处别名须保持可见。
    pub(super) fn on_keyword(&mut self, word: &str) {
        match word {
            "SELECT" | "WITH" | "VALUES" | "TABLE" => self.open_term(),
            "UNION" | "MINUS" | "INTERSECT" | "EXCEPT" => self.pending_sibling = true,
            "LIMIT" | "OFFSET" | "FETCH" => self.end_term(),
            _ => {}
        }
    }

    /// 开启查询项：pending 时先弹出现行项（集合操作兄弟块互不可见），
    /// 再压新 qid（无 pending 时为嵌套子块，压在当前项之上）。
    fn open_term(&mut self) {
        if self.pending_sibling {
            self.stack.pop();
            self.pending_sibling = false;
        }
        self.next_qid += 1;
        self.stack.push(TermEntry {
            qid: self.next_qid,
            ended: false,
        });
    }

    /// 结束最内层查询项：LIMIT/OFFSET/FETCH 是查询的收尾子句，其后
    /// 词元（外层 LIMIT 的 PL 标量、FETCH 的 INTO 目标等）不再处于
    /// 任何查询块内——标记栈顶 ended 使末位分支别名对其不可见。
    /// 条目保留占位（不 pop）：`LIMIT 1 OFFSET 2` 连写时 OFFSET 看到
    /// 的仍是已结束的本项而非父项；空栈（UPDATE/DELETE 等 FROM 域）
    /// 为 no-op。
    fn end_term(&mut self) {
        if let Some(top) = self.stack.last_mut() {
            top.ended = true;
        }
    }

    /// 括号帧进入时的栈深（帧记入 ParenFrame.qdepth，`)` 时 truncate 回卷）。
    pub(super) fn depth(&self) -> usize {
        self.stack.len()
    }

    /// 括号帧退出：截断到进入深度——弹出帧内开出的全部查询项。
    pub(super) fn truncate(&mut self, depth: usize) {
        self.stack.truncate(depth);
    }
}
