//! 第一遍：收集语句的 **表别名**（含子查询；V60）。
//!
//! 名字解析参照 Oracle 语义：SQL 域内的表别名遮蔽外层 PL 同名（探针 G.late——
//! `FROM supplier s` 与 `FOR s IN` 同名时，该句的 `s` 按别名执行——别名在
//! select 列表的限定前缀先于 FROM 出现，故必须先收集后替换）。别名按
//! **查询块帧**记录可见范围（见 [`AliasScopes`]）；表名不做整句抑制——
//! DuckDB 把裸表名解析成整行结构体，`i_item_sk = item` 的参数替换必须保留
//! （C0 守护实测）；表名只在定义位置做位置保护（第二遍）。

use super::scope::{
    from_is_distinct_operator, lparen_opens_query, qualified_table_chain_end, AliasScopes,
    ParenFrame, QueryScope,
};
use ogsql_parser::token::{Token, TokenWithSpan};

/// 第一遍扫描状态：FROM/别名位 + 括号帧栈 + 查询块作用域机。
#[derive(Default)]
struct CollectState {
    names: AliasScopes,
    in_from: bool,
    expect_table: bool,
    alias_armed: bool,
    /// 括号帧栈：query=true 的组内 FROM 算子句；false=表达式括号（函数语法
    /// FROM 不算）。帧携带进入前的 FROM 状态与作用域栈深，`)` 时回卷
    /// （见 ParenFrame）
    paren_q: Vec<ParenFrame>,
    /// 查询项作用域机：SELECT/WITH 开项、UNION 兄弟待决、帧深回卷
    scope: QueryScope,
}

impl CollectState {
    /// 喂一个词元，返回下一下标（限定名链跳转时 > i+1）。
    fn feed(&mut self, sql_text: &str, tokens: &[TokenWithSpan], i: usize) -> usize {
        let tws = &tokens[i];
        let word = sql_text[tws.span.start..tws.span.end].to_ascii_uppercase();
        match &tws.token {
            Token::Keyword(_) => {
                self.feed_keyword(sql_text, tokens, i, &word);
                i + 1
            }
            Token::Ident(_) | Token::QuotedIdent(_) => self.feed_ident(tokens, i, &word),
            Token::LParen => {
                self.feed_lparen(sql_text, tokens, i);
                i + 1
            }
            Token::RParen => {
                self.feed_rparen();
                i + 1
            }
            Token::Comma => {
                if self.in_from {
                    self.expect_table = true;
                }
                self.alias_armed = false;
                i + 1
            }
            _ => {
                self.alias_armed = false;
                i + 1
            }
        }
    }

    fn feed_keyword(&mut self, sql_text: &str, tokens: &[TokenWithSpan], i: usize, word: &str) {
        // 查询级关键字先处置作用域机（SELECT/WITH 开项、UNION 兄弟待决），
        // 再走 FROM/子句状态迁移——两遍必须同口径才能对齐 qid 序列
        if self.paren_q.last().map(|f| f.query).unwrap_or(true) {
            self.scope.on_keyword(word);
        }
        match word {
            "FROM" => {
                // 只认查询子句 FROM：DISTINCT FROM 运算符与表达式括号域内
                // 的函数语法 FROM 不进入 FROM 状态
                if self.paren_q.last().map(|f| f.query).unwrap_or(true)
                    && !from_is_distinct_operator(tokens, sql_text, i)
                {
                    self.in_from = true;
                    self.expect_table = true;
                    self.alias_armed = false;
                }
            }
            "JOIN" | "UPDATE" | "INTO" => {
                self.in_from = true;
                self.expect_table = true;
                self.alias_armed = false;
            }
            "WHERE" | "GROUP" | "HAVING" | "ORDER" | "LIMIT" | "OFFSET" | "UNION" | "MINUS"
            | "INTERSECT" | "EXCEPT" | "SET" | "VALUES" | "SELECT" | "CONNECT" | "START"
            | "RETURNING" => {
                self.in_from = false;
                self.expect_table = false;
                self.alias_armed = false;
            }
            "ON" => {
                self.expect_table = false;
                self.alias_armed = false;
            }
            // `FROM t AS x`：AS 不打断别名位（x 仍按别名登记）
            "AS" => {}
            _ => self.alias_armed = false,
        }
    }

    /// Ident/QuotedIdent：别名登记（按所在查询块记作用域）或表名消费
    /// （限定名链整链跳过，别名位在链尾）。
    fn feed_ident(&mut self, tokens: &[TokenWithSpan], i: usize, word: &str) -> usize {
        if self.alias_armed && self.in_from {
            // 表别名定义：按所在查询项记录作用域（限定前缀在 select
            // 列表先于 FROM 出现，故必须先收集后替换）
            let scope = self.scope.current();
            self.names
                .entry(word.to_ascii_lowercase())
                .or_default()
                .insert(scope);
            self.alias_armed = false;
            return i + 1;
        }
        if self.expect_table {
            // 表名定义：**不登记**（裸表名在表达式里是整行结构体，参数
            // 替换必须保留——C0 守护实测），只推进状态等待别名；
            // 限定名链 `name(.name)*` 整链跳过，别名位在链尾
            self.expect_table = false;
            self.alias_armed = self.in_from;
            return qualified_table_chain_end(tokens, i);
        }
        i + 1
    }

    /// `(`：表因子括号消耗 expect_table；查询域 `(` 分配 qid 并压栈。
    fn feed_lparen(&mut self, sql_text: &str, tokens: &[TokenWithSpan], i: usize) {
        if self.expect_table {
            // 表因子括号（派生表/表函数）：组后 Ident 仍是外层别名位；
            // 组内**正常扫描**——别名靠全集/位置规则，PL 变量仍须替换
            self.expect_table = false;
            self.alias_armed = self.in_from;
        }
        let query = lparen_opens_query(tokens, sql_text, i);
        // `(` 查询帧本身不压作用域栈：帧内 SELECT/WITH 各自开查询项，
        // `)` 按 qdepth 截断回卷（UNION 兄弟替换/pop 语义见 QueryScope）
        self.paren_q.push(ParenFrame {
            query,
            qdepth: self.scope.depth(),
            in_from: self.in_from,
            expect_table: self.expect_table,
            alias_armed: self.alias_armed,
        });
        self.in_from = false;
        self.expect_table = false;
        self.alias_armed = false;
    }

    /// `)`：弹帧回卷 FROM 状态与作用域栈深（帧内查询项全部弹出）。
    fn feed_rparen(&mut self) {
        if let Some(f) = self.paren_q.pop() {
            self.scope.truncate(f.qdepth);
            self.in_from = f.in_from;
            self.expect_table = f.expect_table;
            self.alias_armed = f.alias_armed;
        }
    }
}

pub(super) fn collect_sql_names(sql_text: &str, tokens: &[TokenWithSpan]) -> AliasScopes {
    let mut st = CollectState::default();
    let mut i = 0usize;
    while i < tokens.len() {
        i = st.feed(sql_text, tokens, i);
    }
    st.names
}
