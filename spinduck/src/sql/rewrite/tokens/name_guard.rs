//! 第二遍状态机：按第一遍的别名集 + 位置规则，判定词元处置。
//! 位置规则：
//! - 别名（第一遍集合，按查询块作用域可见）：整句抑制（限定前缀在 FROM 前
//!   出现，必须预收集）；
//! - 表名（FROM/JOIN/UPDATE/INTO 之后的 Ident，含 `name(.name)*` 限定链）：
//!   **位置保护**——裸表名在表达式里是整行结构体（DuckDB），替换必须保留
//!   （C0 守护实测）；
//! - `AS` 之后的别名定义（单词元；D0/sudf_8：列别名与局部变量同名）；
//! - `INTO 表名 (` 的列清单括号域（X2：列名与循环变量同名）。

use super::name_collect::CollectedNames;
use super::scope::{
    from_is_distinct_operator, lparen_opens_query, next_is_into_col_paren,
    qualified_table_chain_end, AliasScopes, ParenFrame, QueryScope, SetOutputs,
};
use ogsql_parser::token::{Token, TokenWithSpan};
use std::collections::BTreeMap;

pub(super) enum GuardAction {
    /// SQL 域标识符：原样输出，不替换
    Protect,
    /// 正常扫描
    Scan,
}

pub(super) struct SqlNameGuard {
    aliases: AliasScopes,
    /// 集合操作输出别名 → 集合 id 集合（首支 AS 名；集合尾 ORDER BY
    /// 与外层上下文可见，成员体/LIMIT 域不可见——十轮阻断）
    set_outputs: SetOutputs,
    /// 集合 id → 首支成员 qid（第一遍产物）：守卫遍流式扫描时 UNION
    /// 尚未到达、成员项 set 字段为 None，首支查询体内的输出别名不可见
    /// 须由本映射补查（十一轮阻断 2）
    set_members: BTreeMap<u64, u64>,
    in_from: bool,
    expect_table: bool,
    alias_armed: bool,
    as_protect: bool,
    into_armed: bool,
    /// INTO 目标是限定名且列清单 `(` 在后：`.ident` 后缀词元不清 into_armed
    into_chain: bool,
    insert_cols: Option<usize>,
    /// FROM 表名限定名链的剩余词元下标（`.`/链段）：链内词元一律
    /// 位置保护（表名组成部分），链尽武装别名位（V60 六轮阻断 1）
    table_chain_until: Option<usize>,
    /// 查询项作用域机（与 collect_sql_names 同口径——两遍必须产出
    /// 相同 qid 序列才能对齐别名可见范围）
    scope: QueryScope,
    /// 括号帧栈（同 collect_sql_names）：query 帧内 FROM 算子句
    paren_q: Vec<ParenFrame>,
}

impl SqlNameGuard {
    pub(super) fn new(names: CollectedNames) -> Self {
        Self {
            aliases: names.aliases,
            set_outputs: names.set_outputs,
            set_members: names.set_members,
            in_from: false,
            expect_table: false,
            alias_armed: false,
            as_protect: false,
            into_armed: false,
            into_chain: false,
            insert_cols: None,
            table_chain_until: None,
            scope: QueryScope::new(),
            paren_q: Vec::new(),
        }
    }

    /// 别名在当前位置是否可见：作用域 0（非查询语句 FROM 域）恒可见；
    /// 帧 id 须在当前查询项祖先栈内（相关子查询引用祖先别名保持；
    /// UNION 兄弟分支/CTE 体等内层定义不外泄——见 QueryScope）。
    fn alias_visible(&self, lower: &str) -> bool {
        let Some(scopes) = self.aliases.get(lower) else {
            return false;
        };
        self.scope.visible(scopes)
    }

    /// 集合输出别名在当前位置是否可见：不在 LIMIT/OFFSET/FETCH 表达式
    /// 域，无该集合的未完成成员项（成员分支体内/兄弟分支不可见；
    /// 集合尾 ORDER BY 与 `)` 回卷后的外层上下文可见），且首支成员
    /// 查询项不在活动栈内——`SELECT s AS s` 的表达式 s 在 UNION 成立
    /// 前不得按输出列名保护（十一轮阻断 2）。
    fn set_output_visible(&self, lower: &str) -> bool {
        let Some(sets) = self.set_outputs.get(lower) else {
            return false;
        };
        if self.scope.outputs_off() {
            return false;
        }
        sets.iter().any(|id| {
            let member_open = self
                .set_members
                .get(id)
                .is_some_and(|&m| self.scope.term_open(m));
            !member_open && self.scope.set_ready(id)
        })
    }

    /// 每词元喂一次；返回处置动作。
    pub(super) fn protect(
        &mut self,
        sql_text: &str,
        tokens: &[TokenWithSpan],
        i: usize,
        tws: &TokenWithSpan,
    ) -> GuardAction {
        let word = sql_text[tws.span.start..tws.span.end].to_ascii_uppercase();
        if self.insert_cols.is_some() {
            // INSERT 列清单括号域：一律抑制，深度归零解除
            self.feed_insert_cols(&tws.token);
            return GuardAction::Protect;
        }
        if let Some(e) = self.table_chain_until {
            // FROM 表名限定名链：`.`/链段词元一律位置保护（表名组成部分，
            // 不得替换）；链尽重新武装别名位（`main.item item` 的真别名）
            if i < e {
                return GuardAction::Protect;
            }
            self.table_chain_until = None;
            self.alias_armed = self.in_from;
        }
        if self.feed_pending_windows(&tws.token) {
            return GuardAction::Protect;
        }
        if self.feed_into_chain(&tws.token) {
            return GuardAction::Scan;
        }
        match &tws.token {
            Token::Keyword(_) => {
                self.feed_keyword(sql_text, tokens, i, &word);
                GuardAction::Scan
            }
            Token::Ident(_) | Token::QuotedIdent(_) => self.feed_ident(tokens, i, &word),
            Token::LParen => self.feed_lparen(sql_text, tokens, i),
            Token::RParen => {
                self.feed_rparen();
                GuardAction::Scan
            }
            Token::Comma => {
                self.feed_comma();
                GuardAction::Scan
            }
            // 注释/提示对守卫状态透明（`INTO /*c*/ t (cols)`、`FROM t /*c*/ x`）
            Token::Comment(_) | Token::Hint(_) => GuardAction::Scan,
            _ => {
                self.into_armed = false;
                self.alias_armed = false;
                GuardAction::Scan
            }
        }
    }

    /// INSERT 列清单括号域深度维护（域内词元一律 Protect）。
    fn feed_insert_cols(&mut self, tok: &Token) {
        let Some(d) = self.insert_cols else {
            return;
        };
        match tok {
            Token::LParen => self.insert_cols = Some(d + 1),
            Token::RParen => {
                self.insert_cols = if d == 1 { None } else { Some(d - 1) };
            }
            _ => {}
        }
    }

    /// AS 别名窗口：仅 Ident/QuotedIdent 消费为 Protect，注释/提示穿透，
    /// 其余任何词元（含类型 Keyword，如 CAST(x AS DECIMAL) 的 DECIMAL）
    /// 都终结窗口——否则保护会武装到下一个无关 Ident（记录变量 r 误保护）。
    /// 返回 true = 本词元已由窗口处置（Protect）。
    fn feed_pending_windows(&mut self, tok: &Token) -> bool {
        if self.as_protect && !matches!(tok, Token::Comment(_) | Token::Hint(_)) {
            self.as_protect = false;
            if matches!(tok, Token::Ident(_) | Token::QuotedIdent(_)) {
                return true;
            }
        }
        false
    }

    /// INTO 限定名链（`INTO s.t (` 的 `.t`）：链上词元不清 into_armed，
    /// 其余词元终结链（列清单 `(` 由 into_armed 分支接走）。
    /// 返回 true = 链上词元，直接 Scan。
    fn feed_into_chain(&mut self, tok: &Token) -> bool {
        if !self.into_chain {
            return false;
        }
        match tok {
            Token::Dot
            | Token::Ident(_)
            | Token::QuotedIdent(_)
            | Token::Comment(_)
            | Token::Hint(_) => true,
            // 列清单 `(` 穿透到主 match 由 into_armed 分支接走
            Token::LParen => false,
            _ => {
                self.into_chain = false;
                self.into_armed = false;
                false
            }
        }
    }

    /// 关键字分支：查询级关键字先处置作用域机（与 collect 同口径），
    /// 再做子句状态迁移（全部返回 Scan）。
    fn feed_keyword(&mut self, sql_text: &str, tokens: &[TokenWithSpan], i: usize, word: &str) {
        let in_query = self.paren_q.last().map(|f| f.query).unwrap_or(true);
        if in_query {
            // 返回值（SetFormed）只服务第一遍的输出别名提升，第二遍忽略
            let _ = self.scope.on_keyword(word);
        }
        match word {
            "AS" => self.as_protect = true,
            "INTO" => {
                self.in_from = true;
                self.expect_table = true;
                self.alias_armed = false;
                // 列清单括号域只允许紧跟 INTO 目标/表名的 `(`（见
                // expect_table 分支的前瞻解除）；SELECT..INTO/FETCH..INTO
                // 的目标后必有其他词元，不会误挂
                self.into_armed = true;
            }
            "FROM" => {
                // 只认查询子句 FROM：DISTINCT FROM 运算符与表达式括号域
                // 内的函数语法 FROM 不进入 FROM 状态（否则 `(expr)` 会被
                // 当子查询组整体跳过，组内 PL 变量失去替换）
                if in_query && !from_is_distinct_operator(tokens, sql_text, i) {
                    self.in_from = true;
                    self.expect_table = true;
                    self.alias_armed = false;
                } else {
                    self.into_armed = false;
                    self.alias_armed = false;
                }
            }
            "JOIN" | "UPDATE" => {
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
            // `TABLE name`（TABLE 语句/集合分支）：name 是关系名位置，
            // 位置保护不得按 PL 变量绑定（十一轮阻断 3）
            "TABLE" if in_query => {
                self.expect_table = true;
                self.alias_armed = false;
                self.into_armed = false;
            }
            _ => {
                self.into_armed = false;
                self.alias_armed = false;
            }
        }
    }

    /// Ident/QuotedIdent 分支：别名可见保护 → 表名位置保护（含限定名链
    /// 登记）→ 别名位兜底 → 放行扫描。
    fn feed_ident(&mut self, tokens: &[TokenWithSpan], i: usize, word: &str) -> GuardAction {
        if self.alias_visible(&word.to_ascii_lowercase()) {
            return GuardAction::Protect;
        }
        if self.set_output_visible(&word.to_ascii_lowercase()) {
            return GuardAction::Protect;
        }
        if self.expect_table {
            // 表名：位置保护（裸表名在表达式里是整行结构体，不得替换）。
            // 限定名链 `name(.name)*` 的链段由 table_chain_until 逐词元
            // 保护；INSERT 列清单只允许紧跟表名的 `(`（跳过注释词元
            // 前瞻）——其余后续词元一律解除
            self.expect_table = false;
            let chain_end = qualified_table_chain_end(tokens, i);
            if chain_end > i + 1 {
                self.table_chain_until = Some(chain_end);
            }
            self.alias_armed = self.in_from;
            if self.into_armed {
                if next_is_into_col_paren(tokens, i) {
                    self.into_chain = true;
                } else {
                    self.into_armed = false;
                }
            }
            return GuardAction::Protect;
        }
        if self.alias_armed && self.in_from {
            // 第一遍漏网的别名兜底（QuotedIdent 别名等）
            self.alias_armed = false;
            return GuardAction::Protect;
        }
        self.into_armed = false;
        GuardAction::Scan
    }

    /// `(` 分支：INSERT 列清单域优先；表因子括号消耗 expect_table；
    /// 查询域 `(` 压帧栈（帧本身不压作用域栈——帧内 SELECT/WITH 各自开
    /// 查询项，`)` 按 qdepth 截断回卷，见 QueryScope）。
    fn feed_lparen(&mut self, sql_text: &str, tokens: &[TokenWithSpan], i: usize) -> GuardAction {
        if self.into_armed {
            // INSERT INTO 表 ( 列清单：括号域抑制（对 paren_q 不可见——
            // 其内部词元提前 Protect 返回，不进出帧栈，天然平衡）
            self.insert_cols = Some(1);
            self.into_armed = false;
            self.into_chain = false;
            return GuardAction::Protect;
        }
        if self.expect_table {
            // 表因子括号（派生表/表函数）：组后 Ident 是外层别名位；
            // 组内**正常扫描**——别名由全集/位置规则保护，组内 PL 变量
            // 仍须替换（整体跳过会让 `FROM (SELECT … = p_x)` 绑定失败）
            self.expect_table = false;
            self.alias_armed = self.in_from;
        }
        let query = lparen_opens_query(tokens, sql_text, i);
        self.paren_q.push(ParenFrame {
            query,
            gdepth: self.scope.gdepth(),
            outputs_off: self.scope.outputs_off(),
            in_from: self.in_from,
            expect_table: self.expect_table,
            alias_armed: self.alias_armed,
        });
        self.scope.enter_group();
        self.in_from = false;
        self.expect_table = false;
        self.alias_armed = false;
        self.into_armed = false;
        GuardAction::Scan
    }

    /// `)` 分支：弹帧回卷 FROM 状态与作用域栈深（帧内查询项全部弹出）。
    fn feed_rparen(&mut self) {
        if let Some(f) = self.paren_q.pop() {
            self.scope.close_group(f.gdepth, f.outputs_off, f.query);
            self.in_from = f.in_from;
            self.expect_table = f.expect_table;
            self.alias_armed = f.alias_armed;
        }
        self.into_armed = false;
    }

    /// `,` 分支：FROM 域内逗号开启下一表因子的表名位。
    fn feed_comma(&mut self) {
        if self.in_from {
            self.expect_table = true;
        }
        self.into_armed = false;
        self.alias_armed = false;
    }
}
