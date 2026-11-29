//! SQL 名字守卫共享词法工具：括号帧、限定名链扫描、词元前瞻。
//! 由 [`super::name_collect`]（第一遍别名收集）与
//! [`super::name_guard`]（第二遍位置保护）共用，保证两遍口径一致。

use ogsql_parser::token::{Token, TokenWithSpan};
use std::collections::{BTreeMap, BTreeSet};

/// 括号帧：查询/表达式域标记 + 进入括号前的状态快照（`)` 时回卷）。
/// 派生表子查询 `(SELECT … WHERE x = $v_p)` 必须**正常扫描**——组内 PL
/// 变量仍要替换；快照回卷保证内层 WHERE/ORDER 等子句状态不泄漏到外层
/// （`FROM (sub) x, t2` 的逗号分隔表因子依赖外层 in_from）。
/// 帧内 LIMIT/OFFSET/FETCH 的输出别名抑制位同样回卷——帧内抑制不外泄。
pub(super) struct ParenFrame {
    /// 组内是查询（SELECT/WITH/VALUES/TABLE 开头）：组内 FROM 算子句
    pub(super) query: bool,
    /// 进入括号前的括号嵌套深度：`)` 时按深度回卷 QueryScope——弹出
    /// 帧内开出的全部查询项（含同栈深的集合兄弟替换项，见 QueryScope）
    pub(super) gdepth: usize,
    /// 进入括号前的输出别名抑制位（帧内 LIMIT/OFFSET/FETCH 置位，
    /// `)` 恢复——帧内抑制域不外泄到外层集合尾）
    pub(super) outputs_off: bool,
    pub(super) in_from: bool,
    pub(super) expect_table: bool,
    pub(super) alias_armed: bool,
}

/// `(` 是否开启**查询域**（组内首个有效词元是 SELECT/WITH/VALUES/TABLE）：
/// 决定组内的 FROM 是否算查询子句 FROM、VALUES/TABLE 是否开查询项。
/// 表达式括号（函数实参/算术组）内的 FROM 属于
/// `EXTRACT(… FROM …)`、`SUBSTRING(… FROM …)`、`TRIM(… FROM …)`、
/// `OVERLAY(… FROM …)` 等函数语法，不是子句；括号包裹的集合兄弟分支
/// `(VALUES(…))`/`(TABLE t)` 同属查询域（十轮阻断）。
/// 连续 `(` 透明下钻：`((SELECT …) UNION ALL …)` 的外层括号包裹的是
/// 整个集合表达式，首个有效词元在内层 `(` 之后（十一轮阻断 1——
/// 外层帧不认查询域时 UNION/ORDER/LIMIT 不进作用域机，输出别名丢失）。
pub(super) fn lparen_opens_query(tokens: &[TokenWithSpan], sql_text: &str, i: usize) -> bool {
    for t in tokens[i + 1..].iter() {
        match &t.token {
            Token::Comment(_) | Token::Hint(_) | Token::LParen => continue,
            Token::Keyword(_) => {
                let w = &sql_text[t.span.start..t.span.end];
                return w.eq_ignore_ascii_case("SELECT")
                    || w.eq_ignore_ascii_case("WITH")
                    || w.eq_ignore_ascii_case("VALUES")
                    || w.eq_ignore_ascii_case("TABLE");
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

/// 集合操作输出别名 → 所属集合 id 集合。输出名（首支 `AS` 别名）不是
/// 表别名：只在**集合尾 ORDER BY 与外层上下文**可见，成员分支体内与
/// LIMIT/OFFSET/FETCH 表达式域不可见（十轮阻断：`SELECT 5 AS s UNION
/// ALL SELECT s FROM sys_dummy ORDER BY s LIMIT s` 的 ORDER BY s 须保留、
/// LIMIT s 须绑 PL 标量）。
pub(super) type SetOutputs = BTreeMap<String, BTreeSet<u64>>;

/// 集合操作刚成立的事件：首个成员项携带本集合的全部输出别名候选
/// （UNION/MINUS/INTERSECT/EXCEPT 首次作用于该查询项时产生；
/// 同一集合链的后续集合算子不再产生——输出名只取首支）。
pub(super) struct SetFormed {
    /// 集合 id（QueryScope 内部分配，两遍同口径）
    pub(super) set: u64,
    /// 首支成员查询项 qid（其 select 列表 AS 别名即输出名）
    pub(super) member: u64,
}

/// 栈内查询项条目：`ended` = 已被 LIMIT/OFFSET/FETCH 终止——其别名对
/// 后续词元不可见，但条目保留占位：同一查询的 OFFSET/FETCH 不得再
/// 重复结束父项（`LIMIT 1 OFFSET 2`、`OFFSET n ROWS FETCH NEXT m
/// ROWS ONLY` 是合法连写；盲 pop 会把外层查询项弹掉）。
/// `body_done` = 成员查询体已结束（集合尾 ORDER BY/LIMIT/OFFSET/FETCH
/// 到达）——集合输出别名自此可见。`set` = 所属集合操作 id（None =
/// 非集合成员）。`gdepth` = 开项时的括号嵌套深度（帧回卷按深度截断，
/// 同栈深的兄弟替换项同样弹出）。
struct TermEntry {
    qid: u64,
    ended: bool,
    body_done: bool,
    set: Option<u64>,
    gdepth: usize,
}

/// 查询块作用域机：活动查询项（term）qid 栈 + 集合操作兄弟待决 +
/// 集合输出别名可见性。
///
/// 可见性不变式（V60 七轮复审）：别名在**定义查询项 + 嵌套祖先项**
/// 可见；以下互不可见——
/// - `UNION`/`MINUS`/`INTERSECT`/`EXCEPT` 的兄弟分支（七轮阻断 1：
///   `… FROM supplier s UNION ALL SELECT s FROM sys_dummy` 的 s 曾被
///   兄弟分支别名抑制 → 外层 PL 变量 s 未替换、KERNEL-0010，参照 1,9）；
/// - CTE 体与主查询等文本后继块（七轮阻断 2：`WITH c AS (…) SELECT …
///   FROM c, supplier2 s` 的 CTE 体内 s 曾被主查询别名抑制）。
///
/// 集合输出别名不变式（十轮阻断）：首支 `AS` 别名登记到**集合 id**
/// （非成员 qid）——成员分支体内不可见（兄弟隔离不回退），集合尾
/// ORDER BY 与 `)` 回卷后的外层上下文可见；LIMIT/OFFSET/FETCH 表达式
/// 域整体抑制（LIMIT 不接受列引用，`LIMIT s` 的 s 只能是 PL 标量）。
///
/// 查询项 = SELECT/WITH/VALUES/TABLE 开启的查询块；`(` 查询帧本身不压
/// 栈（其内容由内部查询关键字各自开项），帧经 `gdepth` 截断回卷。
#[derive(Default)]
pub(super) struct QueryScope {
    /// 查询项 qid 栈（栈顶 = 最内层项；别名可见范围 = 未 ended 项）
    stack: Vec<TermEntry>,
    next_qid: u64,
    /// 集合 id 分配器
    set_seq: u64,
    /// 集合 id → 成立时的括号深度（ORDER BY 只在集合本层生效——
    /// 括号成员自身的 ORDER BY 不触发集合尾）
    set_gdepth: BTreeMap<u64, usize>,
    /// 各括号层最近成立的集合 id（栈空跨帧延续兜底：
    /// `a UNION (b) UNION c` 的 c 仍属同一集合）
    level_set: BTreeMap<usize, u64>,
    /// 集合操作后待决：下一个 SELECT/WITH/VALUES/TABLE 开启兄弟块
    /// （弹旧项再压新项）
    pending_sibling: bool,
    /// 待决兄弟块的集合归属（弹光栈时仍能把新项挂回集合）
    pending_set: Option<u64>,
    /// 括号嵌套深度（两遍一致递增/回卷；帧内项以此标记归属）
    gdepth: usize,
    /// LIMIT/OFFSET/FETCH 表达式域：集合输出别名不可见
    outputs_off: bool,
    /// `)` 回卷弹出的最内层查询项 (qid, 回卷后 gdepth)：括号首支
    /// `(SELECT … AS s) UNION ALL …` 的 UNION 在弹栈后才出现，
    /// 首支输出别名须经此成员 qid 提升（十一轮阻断 1）
    closed_last: Option<(u64, usize)>,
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

    /// 集合 id 当前是否无未完成成员项（成员分支体内/兄弟分支不可见；
    /// 集合尾 ORDER BY（成员 body_done）与帧回卷后的外层上下文满足）。
    /// 首支成员项自身的开放检查由调用方结合第一遍的 set→member 映射
    /// 完成（守卫遍是流式的，UNION 之前栈内项尚未编入集合，
    /// 见 name_guard::set_output_visible）。
    pub(super) fn set_ready(&self, id: &u64) -> bool {
        !self
            .stack
            .iter()
            .any(|e| e.set == Some(*id) && !e.body_done)
    }

    /// 查询项 qid 当前是否在活动栈内未完成（供集合首支成员开放检查：
    /// `SELECT s AS s` 的表达式 s 在 UNION 成立前不得按输出别名保护，
    /// 十一轮阻断 2）。
    pub(super) fn term_open(&self, qid: u64) -> bool {
        self.stack.iter().any(|e| e.qid == qid && !e.body_done)
    }

    /// 当前括号嵌套深度（ParenFrame 记入，`)` 时回卷比对）。
    pub(super) fn gdepth(&self) -> usize {
        self.gdepth
    }

    /// 输出别名抑制位当前值（ParenFrame 记入，`)` 恢复）。
    pub(super) fn outputs_off(&self) -> bool {
        self.outputs_off
    }

    /// `(` 进入：括号深度 +1（两遍同口径）。
    pub(super) fn enter_group(&mut self) {
        self.gdepth += 1;
    }

    /// `)` 回卷：弹出深于帧深 `gd` 的全部查询项（帧内开出的项——
    /// 包括栈深未增长的集合兄弟替换项），恢复括号深与输出抑制位。
    /// 记录最后弹出的项为候选集合首支：`(SELECT … AS s) UNION ALL …`
    /// 的 UNION 在 `)` 之后才出现，首支输出别名靠它提升（十一轮阻断 1）。
    pub(super) fn close_group(&mut self, gd: usize, outputs_off: bool, query_frame: bool) {
        let mut last_qid = None;
        while self.stack.last().is_some_and(|e| e.gdepth > gd) {
            last_qid = self.stack.pop().map(|e| e.qid);
        }
        if let Some(qid) = last_qid {
            self.closed_last = Some((qid, gd));
        } else if query_frame {
            if let Some(closed) = &mut self.closed_last {
                // 空查询帧回卷（外层括号只包查询块不含词元）：已闭合块
                // 随深度继续上浮，UNION 仍可在更外层把它当首支
                if closed.1 > gd {
                    closed.1 = gd;
                }
            }
        }
        self.gdepth = gd;
        self.outputs_off = outputs_off;
    }

    /// 查询级关键字处置（仅查询域调用）：SELECT/WITH/VALUES/TABLE 开启
    /// 新查询项；UNION/MINUS/INTERSECT/EXCEPT 置兄弟待决并把当前项编入
    /// 集合（首次产生 SetFormed）；ORDER 是集合尾子句——末位成员查询体
    /// 结束（成员自身 ORDER BY 在括号帧内，其集合深度不匹配不触发）；
    /// LIMIT/OFFSET/FETCH 结束最内层查询项并抑制输出别名（八轮阻断：
    /// `… UNION ALL SELECT … FROM sys_dummy s LIMIT s` 的末位项别名 s
    /// 曾在外层 LIMIT 仍活跃 → PL 变量 s 未替换、KERNEL-0010，参照
    /// result={1,2}）。返回集合成立事件供第一遍提升输出别名。
    pub(super) fn on_keyword(&mut self, word: &str) -> Option<SetFormed> {
        match word {
            "SELECT" | "WITH" | "VALUES" | "TABLE" => {
                self.open_term();
                None
            }
            "UNION" | "MINUS" | "INTERSECT" | "EXCEPT" => self.mark_set_op(),
            "ORDER" => {
                // 集合尾 ORDER BY：仅当栈顶项属本层集合时结束其查询体
                // （括号成员自身的 ORDER BY 处于更深 gdepth，不触发）
                let set_tail = self
                    .stack
                    .last()
                    .and_then(|t| t.set)
                    .is_some_and(|id| self.set_gdepth.get(&id) == Some(&self.gdepth));
                if set_tail {
                    if let Some(top) = self.stack.last_mut() {
                        top.body_done = true;
                    }
                }
                None
            }
            "LIMIT" | "OFFSET" | "FETCH" => {
                self.outputs_off = true;
                self.end_term();
                None
            }
            _ => None,
        }
    }

    /// 集合操作词：置兄弟待决；栈顶项首次编入集合时分配集合 id 并产生
    /// SetFormed（输出别名提升点）。同一集合链的后续集合算子
    /// （`a UNION b UNION c`）不再产生——输出名只取首支；栈空跨帧
    /// 延续（`a UNION (b) UNION c`）经 level_set 兜底沿用本层集合。
    fn mark_set_op(&mut self) -> Option<SetFormed> {
        self.pending_sibling = true;
        let g = self.gdepth;
        if let Some(top) = self.stack.last_mut() {
            if top.set.is_some() {
                self.pending_set = top.set;
                return None;
            }
            if let Some(&id) = self.level_set.get(&g) {
                top.set = Some(id);
                self.pending_set = Some(id);
                return None;
            }
            self.set_seq += 1;
            self.set_gdepth.insert(self.set_seq, g);
            self.level_set.insert(g, self.set_seq);
            top.set = Some(self.set_seq);
            self.pending_set = Some(self.set_seq);
            return Some(SetFormed {
                set: self.set_seq,
                member: top.qid,
            });
        }
        if let Some(&id) = self.level_set.get(&g) {
            self.pending_set = Some(id);
            return None;
        }
        // 栈空：首支可能是刚 `)` 回卷弹出的括号查询块
        // （`(SELECT … AS s) UNION ALL …`）——以闭合项 qid 立集，
        // 其 AS 输出别名照常提升（十一轮阻断 1）
        if let Some((qid, gd)) = self.closed_last {
            if gd == g {
                self.set_seq += 1;
                self.set_gdepth.insert(self.set_seq, g);
                self.level_set.insert(g, self.set_seq);
                self.pending_set = Some(self.set_seq);
                return Some(SetFormed {
                    set: self.set_seq,
                    member: qid,
                });
            }
        }
        None
    }

    /// 开启查询项：pending 时先弹出现行项（集合操作兄弟块互不可见），
    /// 新项继承集合归属（优先被弹项，其次待决集合兜底）；再压新 qid
    /// （无 pending 时为嵌套子块，压在当前项之上）。
    fn open_term(&mut self) {
        let set = if self.pending_sibling {
            self.pending_sibling = false;
            let inherited = self.stack.pop().and_then(|e| e.set).or(self.pending_set);
            self.pending_set = None;
            inherited
        } else {
            None
        };
        self.next_qid += 1;
        self.stack.push(TermEntry {
            qid: self.next_qid,
            ended: false,
            body_done: false,
            set,
            gdepth: self.gdepth,
        });
    }

    /// 结束最内层查询项：LIMIT/OFFSET/FETCH 是查询的收尾子句，其后
    /// 词元（外层 LIMIT 的 PL 标量、FETCH 的 INTO 目标等）不再处于
    /// 任何查询块内——标记栈顶 ended 使末位分支别名对其不可见，
    /// body_done 使集合输出别名对 LIMIT 表达式域之后可见（实际由
    /// outputs_off 抑制——LIMIT 不接受列引用）。条目保留占位（不 pop）：
    /// `LIMIT 1 OFFSET 2` 连写时 OFFSET 看到的仍是已结束的本项而非
    /// 父项；空栈（UPDATE/DELETE 等 FROM 域）为 no-op。
    fn end_term(&mut self) {
        if let Some(top) = self.stack.last_mut() {
            top.ended = true;
            top.body_done = true;
        }
    }
}
