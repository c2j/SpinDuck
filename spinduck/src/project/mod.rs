//! 研发态项目结构（§12.1 `spinduck.toml` 项目模式）：项目声明 + 用例声明的识别。
//!
//! 引擎与 CLI 只通过本模块定位业务资产（DDL/例程/桩/数据集/基线），
//! 路径与用例定义一律来自 `spinduck.toml` / `*.case.toml`，代码零硬编码。
//! 黄金对比的 harness（tests/golden_*）即本结构的首个消费者。
//!
//! 规模拆分（AGENTS §3，单文件 ≤500 行）：`case`（用例声明）、
//! `fs`（目录扫描与配置读取）；`tests` 为本模块单测。

mod case;
mod entry;
mod fs;
mod manifest;
mod materialize;

#[cfg(test)]
mod tests;

pub use case::{AssertKind, CaseAssert, CaseConfig, CaseKind, Scenario};
pub use entry::EntryConfig;
pub(crate) use manifest::abs_clean_path;
pub use manifest::{manifest_text, sync_runtime_manifest, ManifestSync, SNAPSHOT_FILE};
pub use materialize::MaterializeTableConfig;

use crate::error::EngineError;
use crate::io::MaterializeMode;
use crate::ir::loop_parallel::{LoopParallelConfig, LoopParallelMode};
use crate::ir::set_oriented::SetOrientedMode;
use crate::project::fs::{cfg_err, list_dir_suffix, read_text, sql_files};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 项目声明（`spinduck.toml` 中引擎消费的字段；未识别的段落忽略）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectConfig {
    pub name: String,
    /// 目标内核版本（M1 锚定；与规则文件 probe_duckdb 一致性由 rules probe 校验）
    pub kernel: String,
    /// `[engine].set_oriented`：默认关闭的受限静态集合化。
    pub set_oriented: SetOrientedMode,
    /// `[engine].set_oriented_on_skip`（可选）：`call` 判定行前移策略
    /// （report/error；CLI `--on-skip` 覆盖）。
    pub set_oriented_on_skip: Option<crate::ir::set_oriented::OnSkip>,
    /// `[engine].loop_parallel`：集合化退回后的二级降级并行通道（默认全关）。
    pub loop_parallel: LoopParallelConfig,
    pub ddl_dir: PathBuf,
    pub routines_dir: PathBuf,
    pub stubs_dirs: Vec<PathBuf>,
    pub rules_files: Vec<PathBuf>,
    pub probes_dir: PathBuf,
    pub datasets_dir: PathBuf,
    pub baselines_dir: PathBuf,
    pub home_dir: PathBuf,
    /// `[cases] include` 的条目（如 `cases/*.case.toml`）
    pub case_includes: Vec<String>,
    /// `[[entry]]` 声明：本项目可被调用的存过全名（可多个；链路校验起点）
    pub entries: Vec<EntryConfig>,
    /// `[[io.materialize]]` 声明：每表显式物化通道（缺省 `copy_stream`；逃生门 `insert_batch`）。
    pub materialize: Vec<MaterializeTableConfig>,
    /// `[paths].codeweb`（可选）：codeweb 项目根。缺省时向上查找 `codeweb.toml`。
    pub codeweb_dir: Option<PathBuf>,
    /// 从运行态 `conf/spinduck.runtime.toml` 载入。`root` 改回 `[runtime].source`，快照不回写。
    pub loaded_as_runtime: bool,
    /// 项目根（相对路径基准）。运行态快照载入后这是研发态源目录。
    pub root: PathBuf,
}

impl ProjectConfig {
    /// 读取项目声明；相对路径以项目根为基准解析。
    ///
    /// 声明文件两处（§11.1/§12.1）：研发态 `<dir>/spinduck.toml`（手写真源，优先）、
    /// 运行态 `<dir>/conf/spinduck.runtime.toml`（`compile --sync-manifest` 生成的快照，
    /// 路径已绝对化，故运行态目录自带可加载声明）。
    pub fn load(dir: &Path) -> Result<Self, EngineError> {
        let file = fs::project_file(dir).ok_or_else(|| {
            EngineError::env(
                30,
                format!(
                    "未在 {} 找到项目声明（spinduck.toml 或 conf/spinduck.runtime.toml）",
                    dir.display()
                ),
            )
        })?;
        let text = read_text(&file)?;
        let mut cfg = Self::from_toml_str(&text, dir)?;
        if is_runtime_snapshot(&file) {
            cfg.loaded_as_runtime = true;
            if let Some(source) = runtime_source(&text) {
                cfg.root = source;
            }
        }
        Ok(cfg)
    }

    /// 项目定位：目录本身有声明文件（研发态或运行态快照）直接用，否则向上查找。
    ///
    /// 跨命令共用（compile / deploy / call）：错误消息不绑定子命令名（F7）。
    pub fn locate(start: &Path) -> Result<Self, EngineError> {
        if fs::project_file(start).is_some() {
            return Self::load(start);
        }
        Self::discover(start).ok_or_else(|| {
            EngineError::env(
                30,
                format!(
                    "未在 {} 及其上级目录找到项目声明（spinduck.toml 或 conf/spinduck.runtime.toml）",
                    start.display()
                ),
            )
        })
    }
}

fn engine_options(
    v: &toml::Value,
) -> Result<(SetOrientedMode, Option<crate::ir::set_oriented::OnSkip>), EngineError> {
    let Some(engine) = v.get("engine") else {
        return Ok((SetOrientedMode::Off, None));
    };
    let table = engine
        .as_table()
        .ok_or_else(|| EngineError::env(30, "spinduck.toml: [engine] 必须为表"))?;
    let mode = match table.get("set_oriented") {
        None => Some(SetOrientedMode::Off),
        Some(toml::Value::Boolean(enabled)) => Some((*enabled).into()),
        Some(toml::Value::String(name)) => SetOrientedMode::from_name(name),
        Some(_) => None,
    };
    let mode = mode.ok_or_else(|| {
        EngineError::env(
            30,
            "spinduck.toml: [engine].set_oriented 必须为布尔值或 off/strict/batch-atomic",
        )
    })?;
    let on_skip = match table.get("set_oriented_on_skip") {
        None => None,
        Some(toml::Value::String(name)) => Some(
            crate::ir::set_oriented::OnSkip::from_name(name).ok_or_else(|| {
                EngineError::env(
                    30,
                    "spinduck.toml: [engine].set_oriented_on_skip 必须为 report/error",
                )
            })?,
        ),
        Some(_) => {
            return Err(EngineError::env(
                30,
                "spinduck.toml: [engine].set_oriented_on_skip 必须为 report/error",
            ));
        }
    };
    Ok((mode, on_skip))
}

/// `[engine].loop_parallel`：`"off"|"safe"` / 布尔 / `{ mode, threads, chunk_size, min_rows }`。
fn loop_parallel_option(v: &toml::Value) -> Result<LoopParallelConfig, EngineError> {
    let bad = || {
        EngineError::env(
            30,
            "spinduck.toml: [engine].loop_parallel 必须为布尔值、off/safe 或含 mode/threads/chunk_size/min_rows 的表",
        )
    };
    let Some(engine) = v.get("engine") else {
        return Ok(LoopParallelConfig::default());
    };
    let table = engine
        .as_table()
        .ok_or_else(|| EngineError::env(30, "spinduck.toml: [engine] 必须为表"))?;
    let Some(value) = table.get("loop_parallel") else {
        return Ok(LoopParallelConfig::default());
    };
    let mut cfg = LoopParallelConfig::default();
    match value {
        toml::Value::Boolean(on) => {
            cfg.mode = if *on {
                LoopParallelMode::Safe
            } else {
                LoopParallelMode::Off
            }
        }
        toml::Value::String(name) => {
            cfg.mode = LoopParallelMode::from_name(name).ok_or_else(bad)?;
        }
        toml::Value::Table(t) => {
            if let Some(m) = t.get("mode") {
                cfg.mode =
                    LoopParallelMode::from_name(m.as_str().ok_or_else(bad)?).ok_or_else(bad)?;
            }
            for (key, slot) in [
                ("threads", &mut cfg.threads),
                ("chunk_size", &mut cfg.chunk_size),
                ("min_rows", &mut cfg.min_rows),
            ] {
                if let Some(n) = t.get(key) {
                    *slot = n
                        .as_integer()
                        .and_then(|x| usize::try_from(x).ok())
                        .ok_or_else(bad)?;
                }
            }
        }
        _ => return Err(bad()),
    }
    Ok(cfg)
}

fn is_runtime_snapshot(file: &Path) -> bool {
    let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(parent) = file
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
    else {
        return false;
    };
    name == manifest::SNAPSHOT_FILE && parent == "conf"
}

fn runtime_source(text: &str) -> Option<PathBuf> {
    let value: toml::Value = toml::from_str(text).ok()?;
    let source = value.get("runtime")?.get("source")?.as_str()?;
    let path = PathBuf::from(source);
    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path)
    }
}

impl ProjectConfig {
    /// 逐级发现项目，命中声明后不吞掉配置错误。
    // 门禁与唯一调用方 cli/run/call.rs 一致用 native：gauss 蕴含 native 但不含 cli。
    #[cfg(feature = "native")]
    pub(crate) fn discover_strict(start: &Path) -> Result<Option<Self>, EngineError> {
        start
            .ancestors()
            .find(|d| fs::project_file(d).is_some())
            .map(Self::load)
            .transpose()
    }

    /// 从 `start` 逐级向上查找项目根（含 `spinduck.toml` 或运行态快照的目录）。
    ///
    /// 用途：CLI 编译/校验语料目录时继承所在项目的规则与入口声明，
    /// 避免"口径靠调用参数临时拼装"（§12.1）。找不到返回 `None`（回落内置种子）；
    /// 命中但解析失败同样返回 `None`——显式错误路径由 `ProjectConfig::load` 承担
    /// （调用方需要严格语义时直接传项目根）。
    pub fn discover(start: &Path) -> Option<Self> {
        start
            .ancestors()
            .find(|d| fs::project_file(d).is_some())
            .and_then(|root| Self::load(root).ok())
    }

    /// 从 TOML 文本解析（root 为相对路径基准）。
    pub fn from_toml_str(text: &str, root: &Path) -> Result<Self, EngineError> {
        let v: toml::Value = toml::from_str(text).map_err(|e| cfg_err("spinduck.toml", e))?;
        let project = v
            .get("project")
            .ok_or_else(|| EngineError::env(30, "spinduck.toml: 缺少 [project] 段"))?;
        let name = project
            .get("name")
            .and_then(|x| x.as_str())
            .ok_or_else(|| EngineError::env(30, "spinduck.toml: [project].name 必填"))?;
        let kernel = project
            .get("kernel")
            .and_then(|x| x.as_str())
            .unwrap_or_default();
        let paths = v
            .get("paths")
            .cloned()
            .unwrap_or(toml::Value::Table(Default::default()));
        let get_path = |key: &str, default: &str| -> PathBuf {
            paths
                .get(key)
                .and_then(|x| x.as_str())
                .map(|s| root.join(s))
                .unwrap_or_else(|| root.join(default))
        };
        let stubs_dirs = match paths.get("stubs") {
            Some(toml::Value::Array(a)) => a
                .iter()
                .filter_map(|x| x.as_str())
                .map(|s| root.join(s))
                .collect(),
            Some(toml::Value::String(s)) => vec![root.join(s)],
            _ => Vec::new(),
        };
        let rules_files = match paths.get("rules") {
            Some(toml::Value::Array(a)) => a
                .iter()
                .filter_map(|x| x.as_str())
                .map(|s| root.join(s))
                .collect(),
            Some(toml::Value::String(s)) => vec![root.join(s)],
            _ => Vec::new(),
        };
        // 只认这一个可选键；其它未知键保持忽略，旧 spinduck.toml 仍然合法。
        let codeweb_dir = paths
            .get("codeweb")
            .and_then(|x| x.as_str())
            .map(|s| root.join(s));
        let cases = v
            .get("cases")
            .cloned()
            .unwrap_or(toml::Value::Table(Default::default()));
        let case_includes = match cases.get("include") {
            Some(toml::Value::Array(a)) => a
                .iter()
                .filter_map(|x| x.as_str())
                .map(String::from)
                .collect(),
            _ => vec!["cases/*.case.toml".to_string()],
        };
        let mut entries = Vec::new();
        for e in v
            .get("entry")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default()
        {
            entries.push(EntryConfig::from_toml_value(&e)?);
        }

        let (set_oriented, set_oriented_on_skip) = engine_options(&v)?;
        let loop_parallel = loop_parallel_option(&v)?;
        let materialize = materialize::parse_io_materialize(&v)?;
        Ok(Self {
            name: name.to_string(),
            kernel: kernel.to_string(),
            set_oriented,
            set_oriented_on_skip,
            loop_parallel,
            ddl_dir: get_path("ddl", "sql/ddl"),
            routines_dir: get_path("routines", "sql/routines"),
            stubs_dirs,
            rules_files,
            probes_dir: get_path("probes", "probes"),
            datasets_dir: get_path("datasets", "cases/datasets"),
            baselines_dir: get_path("baselines", "cases/baselines"),
            home_dir: get_path("home", ".spinduck"),
            case_includes,
            entries,
            materialize,
            codeweb_dir,
            loaded_as_runtime: false,
            root: root.to_path_buf(),
        })
    }

    /// 按表名（大小写不敏感）查询显式物化通道；未声明的表默认 `CopyStream`。
    pub fn materialize_mode(&self, table: &str) -> MaterializeMode {
        let key = table.to_ascii_lowercase();
        self.materialize
            .iter()
            .find(|m| m.table == key)
            .map(|m| m.mode)
            .unwrap_or_default()
    }

    /// 每表显式物化通道映射（键为归一小写表名），供 CLI / 并行调度消费。
    pub fn materialize_modes(&self) -> BTreeMap<String, MaterializeMode> {
        self.materialize
            .iter()
            .map(|m| (m.table.clone(), m.mode))
            .collect()
    }

    /// 表/序列 DDL（`sql/ddl/*.sql` 与 `sql/ddl/tables/*.sql`，排序合并）。
    ///
    /// 约定：表在 `sql/ddl/` 或 `sql/ddl/tables/`（两侧都建）；
    /// 视图在 `sql/ddl/views/`（两侧都建，被测侧走同一改写管线）。
    pub fn ddl_files(&self) -> Result<Vec<PathBuf>, EngineError> {
        let mut out = sql_files(&self.ddl_dir, false)?;
        out.extend(sql_files(&self.ddl_dir.join("tables"), false)?);
        out.sort();
        Ok(out)
    }

    /// 视图源码（`sql/ddl/views/*.sql`）：只用于参照侧部署。
    pub fn view_files(&self) -> Result<Vec<PathBuf>, EngineError> {
        sql_files(&self.ddl_dir.join("views"), false)
    }

    /// 例程源码（`sql/routines/*.sql`，排序）。
    pub fn routine_files(&self) -> Result<Vec<PathBuf>, EngineError> {
        sql_files(&self.routines_dir, false)
    }

    /// 数据集种子（`cases/datasets/*.sql`，排序）。
    pub fn dataset_files(&self) -> Result<Vec<PathBuf>, EngineError> {
        sql_files(&self.datasets_dir, false)
    }

    /// 桩包源码（`[paths].stubs` 各目录的 `*.sql`，按目录顺序拼接）。
    pub fn stub_files(&self) -> Result<Vec<PathBuf>, EngineError> {
        let mut out = Vec::new();
        for d in &self.stubs_dirs {
            out.extend(sql_files(d, false)?);
        }
        Ok(out)
    }

    /// 用例定义（`[cases].include` 中 `*.case.toml`；当前仅支持 `dir/*.suffix` 形态）。
    pub fn case_files(&self) -> Result<Vec<PathBuf>, EngineError> {
        let mut out = Vec::new();
        for pat in &self.case_includes {
            let Some((dir_part, file_pat)) = split_case_pattern(pat) else {
                continue;
            };
            let dir = self.root.join(dir_part);
            let suffix = file_pat.trim_start_matches('*');
            let mut files = list_dir_suffix(&dir, suffix)?;
            out.append(&mut files);
        }
        out.sort();
        Ok(out)
    }
}

/// 拆分 `[cases].include` 模式为 `(目录段, 文件通配)`。
///
/// 跨平台约定：同时将 `/` 与 `\` 视为路径分隔符，确保 Windows 下 `std::path::absolute`
/// 产出的 `C:\proj\cases\*.case.toml` 也能切分且可在 POSIX 宿主上直接单测；
/// 理论上 POSIX 下含字面量 `\` 的目录/文件名不在配置模式支持范围内。
pub(crate) fn split_case_pattern(pat: &str) -> Option<(&str, &str)> {
    pat.rsplit_once(['/', '\\'])
}
