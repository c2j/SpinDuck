//! I/O 层（§13）：数据源/回写接缝。V1 数据源锁定 GaussDB。
//! 连接器依赖外部驱动，按 feature `gauss` 裁剪（无驱动时引擎仍可纯本地运行）。

#[cfg(any(feature = "gauss", all(test, feature = "native")))]
use std::path::Path;

#[cfg(feature = "gauss")]
pub mod gauss;

#[cfg(feature = "gauss")]
pub mod sync;

#[cfg(feature = "gauss")]
pub mod sync_tx;

/// 物化通道模式（`spinduck.toml` `[[io.materialize]]` 与运行时观测共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MaterializeMode {
    /// COPY TO STDOUT CSV → DuckDB COPY FROM（V27 快路径，默认）。
    #[default]
    CopyStream,
    /// 500 行批量多值 INSERT（V26 路径；显式逃生门或快路径入库前失败自动回落）。
    InsertBatch,
}

impl MaterializeMode {
    /// 解析 `spinduck.toml` 中的模式名（严格匹配，未知值返回 `None`）。
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "copy_stream" => Some(Self::CopyStream),
            "insert_batch" => Some(Self::InsertBatch),
            _ => None,
        }
    }

    /// 规范配置名（与 [`Self::from_name`] 互为往返）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CopyStream => "copy_stream",
            Self::InsertBatch => "insert_batch",
        }
    }
}

/// 构造 DuckDB `COPY ... FROM` CSV 加载语句（与 GaussDB `COPY TO STDOUT WITH CSV
/// HEADER DELIMITER ',' NULL '\N'` 成对，作为唯一真相源供生产路径与原生单测共用）。
///
/// `ALLOW_QUOTED_NULLS false`（#21-2）：PG/openGauss `COPY ... WITH CSV NULL '\N'`
/// 对真实 `NULL` 写出未加引号的 `\N`，对字面两字符 `\N` 加双引号写出 `"\N"`；
/// DuckDB 1.5.5 默认会先去引号再比对 `NULLSTR`，导致 `"\N"` 塌缩为 `NULL`。关闭
/// `ALLOW_QUOTED_NULLS` 后仅未加引号的 `\N` 识别为 `NULL`，`"\N"` 完整保真。
#[cfg(any(feature = "gauss", all(test, feature = "native")))]
pub(crate) fn copystream_load_sql(table: &str, cols: &str, csv: &Path) -> String {
    format!(
        "COPY {table} ({cols}) FROM '{}' (FORMAT CSV, HEADER true, \
         DELIMITER ',', QUOTE '\"', ESCAPE '\"', NULLSTR '\\N', ALLOW_QUOTED_NULLS false)",
        csv.display().to_string().replace('\'', "''")
    )
}

#[cfg(feature = "gauss")]
pub use gauss::{
    materialize_parallel, materialize_parallel_with_progress, GaussConn, MaterializeBatch,
    MaterializeOptions, MaterializeOutcome,
};

#[cfg(feature = "gauss")]
pub use sync::{resolve_mode, SyncMode, SyncOutcome};

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;
    use crate::exec::{BindMap, SqlExecutor};
    use crate::sql::DuckExecutor;
    use crate::value::SpinValue;

    #[test]
    fn should_preserve_literal_backslash_n_and_real_null_in_copystream_load_sql() {
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("literal_nullstr.csv");
        // PG/openGauss COPY CSV NULL '\N'：NULL → \N，字面 \N → "\N"，空串 → ""
        let body = concat!(
            "id,v,note,amt,dt\n",
            "1,\\N,x,1.500,2024-01-05\n",
            "2,\"\\N\",\"comma,quote\"\"\nnext-line\",2.250,\\N\n",
            "3,\"\",\\N,\\N,2024-01-06\n",
            "4,foo\\Nbar,plain,-3.125,2024-01-07\n",
        );
        std::fs::write(&csv, body).unwrap();
        let ex = DuckExecutor::open_in_memory().unwrap();
        let ddl = "CREATE TABLE t_n(id INT, v VARCHAR, note VARCHAR, amt DECIMAL(15,3), dt DATE)";
        ex.execute(ddl, &BindMap::new()).unwrap();
        let load = copystream_load_sql("t_n", "id, v, note, amt, dt", &csv);
        ex.execute(&load, &BindMap::new()).unwrap();

        let rows = ex
            .query(
                "SELECT id, v, note, amt, dt FROM t_n ORDER BY id",
                &BindMap::new(),
            )
            .unwrap()
            .fetch_many(10);
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert_eq!(rows[0][1], SpinValue::Null, "未加引号 \\N 必须读成 NULL");
        assert_eq!(rows[0][3], SpinValue::Decimal(1500, 38, 3));
        assert_eq!(rows[0][4], SpinValue::Str("2024-01-05".into()));
        assert_eq!(
            rows[1][1],
            SpinValue::Str("\\N".into()),
            "双引号 \"\\N\" 必须保持字面两字符，不得被 NULLSTR 塌缩为 NULL"
        );
        assert_eq!(
            rows[1][2],
            SpinValue::Str("comma,quote\"\nnext-line".into())
        );
        assert_eq!(rows[1][3], SpinValue::Decimal(2250, 38, 3));
        assert_eq!(rows[1][4], SpinValue::Null, "DATE 列 \\N 必须为 NULL");
        assert_eq!(rows[2][1], SpinValue::Str(String::new()));
        assert_eq!(rows[2][2], SpinValue::Null);
        assert_eq!(rows[2][3], SpinValue::Null);
        assert_eq!(rows[3][1], SpinValue::Str("foo\\Nbar".into()));
        assert_eq!(rows[3][3], SpinValue::Decimal(-3125, 38, 3));
    }
}
