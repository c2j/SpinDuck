//! 项目物化表配置（`spinduck.toml` `[[io.materialize]]`，design §3.3 显式逃生门）。
//!
//! 每表默认走 `copy_stream` 快路径；特殊表（如源端禁 COPY 权限、列形态需走文本）
//! 可显式声明 `mode = "insert_batch"` 跳过快路径。未知 `mode`、空表名或重复表名
//! 在解析阶段显式报 `ENV-0030`（fail-loud）。

use crate::error::EngineError;
use crate::io::MaterializeMode;
use std::collections::BTreeSet;

/// 一条物化表声明（`[[io.materialize]]` 或 `[io].materialize` 数组元素）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializeTableConfig {
    /// 表名（归一 ASCII 小写，与 ENV-0015 / CLI 重复表名校验同口径）。
    pub table: String,
    /// 物化通道模式（缺省 `CopyStream`）。
    pub mode: MaterializeMode,
}

/// 从 `spinduck.toml` 根值解析 `[io].materialize`（含 `[[io.materialize]]` 语法糖）。
pub(crate) fn parse_io_materialize(
    v: &toml::Value,
) -> Result<Vec<MaterializeTableConfig>, EngineError> {
    let Some(io) = v.get("io") else {
        return Ok(Vec::new());
    };
    let io_table = io
        .as_table()
        .ok_or_else(|| EngineError::env(30, "spinduck.toml: [io] 必须为表"))?;
    let Some(raw) = io_table.get("materialize") else {
        return Ok(Vec::new());
    };
    let items = raw
        .as_array()
        .ok_or_else(|| EngineError::env(30, "spinduck.toml: [io].materialize 必须为数组"))?;
    let mut out = Vec::with_capacity(items.len());
    let mut seen = BTreeSet::new();
    for item in items {
        let entry = parse_entry(item)?;
        if !seen.insert(entry.table.clone()) {
            return Err(EngineError::env(
                30,
                format!(
                    "spinduck.toml: [[io.materialize]] 重复表名 '{}'（大小写不敏感）",
                    entry.table
                ),
            ));
        }
        out.push(entry);
    }
    Ok(out)
}

fn parse_entry(v: &toml::Value) -> Result<MaterializeTableConfig, EngineError> {
    match v {
        toml::Value::String(raw) => Ok(MaterializeTableConfig {
            table: normalize_table_name(raw)?,
            mode: MaterializeMode::CopyStream,
        }),
        toml::Value::Table(t) => {
            let raw = t.get("table").and_then(|x| x.as_str()).ok_or_else(|| {
                EngineError::env(30, "spinduck.toml: [[io.materialize]].table 必填")
            })?;
            let mode = match t.get("mode") {
                None => MaterializeMode::CopyStream,
                Some(toml::Value::String(name)) => MaterializeMode::from_name(name).ok_or_else(
                    || {
                        EngineError::env(
                            30,
                            format!(
                                "spinduck.toml: [[io.materialize]].mode 不支持 '{name}'（允许 copy_stream | insert_batch）"
                            ),
                        )
                    },
                )?,
                Some(_) => {
                    return Err(EngineError::env(
                        30,
                        "spinduck.toml: [[io.materialize]].mode 必须为字符串（copy_stream | insert_batch）",
                    ));
                }
            };
            Ok(MaterializeTableConfig {
                table: normalize_table_name(raw)?,
                mode,
            })
        }
        _ => Err(EngineError::env(
            30,
            "spinduck.toml: [io].materialize 条目必须为表名字符串或含 table/mode 的表",
        )),
    }
}

fn normalize_table_name(raw: &str) -> Result<String, EngineError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(EngineError::env(
            30,
            "spinduck.toml: [[io.materialize]].table 不能为空",
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::ProjectConfig;
    use std::path::Path;

    #[test]
    fn should_default_materialize_mode_to_copy_stream_when_io_section_omitted() {
        let cfg = ProjectConfig::from_toml_str("[project]\nname = \"p\"\n", Path::new("/tmp"))
            .expect("无 [io] 段应正常解析");
        assert!(cfg.materialize.is_empty());
        assert_eq!(
            cfg.materialize_mode("any_table"),
            MaterializeMode::CopyStream
        );
    }

    #[test]
    fn should_parse_per_table_materialize_modes_and_lookup_case_insensitively() {
        let toml = r#"
[project]
name = "p"

[[io.materialize]]
table = "MID_FAST"

[[io.materialize]]
table = "mid_explicit_copy"
mode = "copy_stream"

[[io.materialize]]
table = "Mid_Special"
mode = "insert_batch"
"#;
        let cfg = ProjectConfig::from_toml_str(toml, Path::new("/tmp")).expect("合法配置");
        assert_eq!(cfg.materialize.len(), 3);
        assert_eq!(cfg.materialize[0].table, "mid_fast");
        assert_eq!(cfg.materialize[0].mode, MaterializeMode::CopyStream);
        assert_eq!(cfg.materialize[1].mode, MaterializeMode::CopyStream);
        assert_eq!(cfg.materialize[2].table, "mid_special");
        assert_eq!(cfg.materialize[2].mode, MaterializeMode::InsertBatch);
        assert_eq!(
            cfg.materialize_mode("MID_SPECIAL"),
            MaterializeMode::InsertBatch
        );
        assert_eq!(
            cfg.materialize_mode("unlisted_table"),
            MaterializeMode::CopyStream
        );
    }

    #[test]
    fn should_accept_string_shorthand_in_io_materialize_list() {
        let toml = "[project]\nname = \"p\"\n[io]\nmaterialize = [\"T_A\", { table = \"t_b\", mode = \"insert_batch\" }]\n";
        let cfg = ProjectConfig::from_toml_str(toml, Path::new("/tmp")).expect("短写合法");
        assert_eq!(cfg.materialize_mode("t_a"), MaterializeMode::CopyStream);
        assert_eq!(cfg.materialize_mode("t_b"), MaterializeMode::InsertBatch);
    }

    #[test]
    fn should_reject_unknown_materialize_mode_with_env_0030() {
        let toml = r#"
[project]
name = "p"

[[io.materialize]]
table = "t_bad"
mode = "parquet_magic"
"#;
        let err = ProjectConfig::from_toml_str(toml, Path::new("/tmp"))
            .expect_err("未知 mode 必须 fail-loud");
        assert_eq!(err.code.to_string(), "ENV-0030");
        assert!(err.message.contains("parquet_magic"), "{}", err.message);
        assert!(err.message.contains("copy_stream"), "{}", err.message);
        assert!(err.message.contains("insert_batch"), "{}", err.message);
    }

    #[test]
    fn should_reject_duplicate_or_empty_table_in_io_materialize() {
        let dup = r#"
[project]
name = "p"

[[io.materialize]]
table = "T_DUP"
mode = "copy_stream"

[[io.materialize]]
table = "t_dup"
mode = "insert_batch"
"#;
        let err = ProjectConfig::from_toml_str(dup, Path::new("/tmp"))
            .expect_err("大小写等价重复表名必须报错");
        assert_eq!(err.code.to_string(), "ENV-0030");
        assert!(err.message.contains("t_dup"), "{}", err.message);

        let empty = "[project]\nname = \"p\"\n[[io.materialize]]\ntable = \"  \"\n";
        let err =
            ProjectConfig::from_toml_str(empty, Path::new("/tmp")).expect_err("空表名必须报错");
        assert_eq!(err.code.to_string(), "ENV-0030");

        let bad_type = "[project]\nname = \"p\"\n[[io.materialize]]\ntable = \"t1\"\nmode = 42\n";
        let err = ProjectConfig::from_toml_str(bad_type, Path::new("/tmp"))
            .expect_err("非字符串 mode 必须报错");
        assert_eq!(err.code.to_string(), "ENV-0030");
    }
}
