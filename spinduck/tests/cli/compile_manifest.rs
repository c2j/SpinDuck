//! `compile --sync-manifest`：运行态快照同步契约（进程内假导出，零 codeweb 依赖）。
//!
//! issue #38 决策 1：快照名 `conf/spinduck.runtime.toml`；旗标默认关，开启时
//! `manifest:` 行先于 `plan:`；快照覆盖全部 `[[entry]]`（与 `--entry` 子集无关）；
//! 运行态目录不回写；写新名成功后删除旧名 `conf/spinduck.toml` 并打一行说明。

use super::{
    abs_file, compile_project_in_process, cw_graph, write, EXIT_FAIL, EXIT_OK, PACKAGE_X, PROJECT_X,
};

fn project(root: &std::path::Path) -> String {
    write(root, "spinduck.toml", PROJECT_X);
    write(root, "sql/routines/pkg_a.sql", PACKAGE_X);
    abs_file(&root.join("sql/routines/pkg_a.sql"))
}

fn graph(file: &str) -> serde_json::Value {
    cw_graph(
        serde_json::json!([
            {"id": 1, "type": "package", "name": "pkg_a"},
            {"id": 2, "type": "procedure", "name": "prc_x", "file": file}
        ]),
        serde_json::json!([
            {"source": 1, "target": 2, "type": "contains_routine"}
        ]),
    )
}

#[test]
fn should_print_manifest_line_before_plan_when_flag_given() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let file = project(root);
    let (code, out) = compile_project_in_process(root, &[], None, true, graph(&file));
    assert_eq!(code, EXIT_OK, "{out}");
    let snap = root.join(".spinduck/conf/spinduck.runtime.toml");
    assert!(
        out.starts_with(&format!("manifest: {} (updated)", snap.display())),
        "首行须是新名快照路径 + updated：{out}"
    );
    assert!(out.contains("plan: target=pkg_a.prc_x"), "{out}");
    assert!(
        out.contains("compile: entries=1 missing=0 failed=0 dynamic=0"),
        "{out}"
    );
    assert!(snap.is_file(), "快照须落到新名路径");
}

#[test]
fn should_not_write_manifest_without_the_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let file = project(root);
    let (code, out) = compile_project_in_process(root, &[], None, false, graph(&file));
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(
        !out.contains("manifest: "),
        "默认关闭不得打 manifest 行：{out}"
    );
    assert!(
        !root.join(".spinduck/conf").exists(),
        "默认关闭不得落快照（#33 的 stdout 契约不变）"
    );
}

#[test]
fn should_report_unchanged_on_second_sync() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let file = project(root);
    let (code1, out1) = compile_project_in_process(root, &[], None, true, graph(&file));
    assert_eq!(code1, EXIT_OK, "{out1}");
    assert!(out1.contains("(updated)"), "{out1}");
    let (code2, out2) = compile_project_in_process(root, &[], None, true, graph(&file));
    assert_eq!(code2, EXIT_OK, "{out2}");
    assert!(
        out2.contains("(unchanged)"),
        "同内容重复同步须报 unchanged：{out2}"
    );
    assert!(!out2.contains("(updated)"), "{out2}");
}

#[test]
fn should_not_rewrite_snapshot_when_run_from_runtime_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let file = project(root);
    let (_, first) = compile_project_in_process(root, &[], None, true, graph(&file));
    assert!(first.contains("(updated)"), "{first}");
    let snap = root.join(".spinduck/conf/spinduck.runtime.toml");
    let before = std::fs::read_to_string(&snap).unwrap();

    let home = root.join(".spinduck");
    let (code2, second) = compile_project_in_process(&home, &[], None, true, graph(&file));
    assert_eq!(code2, EXIT_OK, "运行态目录须复现同一份干净结论：{second}");
    assert!(
        second.contains("(未改写：本目录即运行态快照)"),
        "快照不得被运行态反向覆盖：{second}"
    );
    assert_eq!(
        std::fs::read_to_string(&snap).unwrap(),
        before,
        "两次同步后快照内容一字不变"
    );
}

#[test]
fn should_snapshot_all_entries_even_with_entry_subset() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        root,
        "spinduck.toml",
        "[project]\nname = \"v\"\nkernel = \"1.5.5\"\n\n[[entry]]\nroutine = \"pkg_a.prc_x\"\n\n[[entry]]\nroutine = \"pkg_a.prc_y\"\n",
    );
    write(root, "sql/routines/pkg_a.sql", PACKAGE_X);
    let file = abs_file(&root.join("sql/routines/pkg_a.sql"));
    let (code, out) = compile_project_in_process(root, &["pkg_a.prc_x"], None, true, graph(&file));
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(
        out.contains("compile: entries=1"),
        "compile 只跑 --entry 子集：{out}"
    );
    let snap = std::fs::read_to_string(root.join(".spinduck/conf/spinduck.runtime.toml")).unwrap();
    assert!(
        snap.contains("pkg_a.prc_x") && snap.contains("pkg_a.prc_y"),
        "快照覆盖全部 [[entry]]，与 --entry 子集无关：{snap}"
    );
}

#[test]
fn should_remove_legacy_snapshot_and_report_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let file = project(root);
    let legacy = root.join(".spinduck/conf/spinduck.toml");
    write(
        root,
        ".spinduck/conf/spinduck.toml",
        "# 旧名快照（生成物）\n",
    );
    let (code, out) = compile_project_in_process(root, &[], None, true, graph(&file));
    assert_eq!(code, EXIT_OK, "{out}");
    assert!(!legacy.exists(), "写新名成功后旧名快照必须删除");
    assert!(out.contains("已删除旧名快照"), "删除须打一行说明：{out}");
    assert!(root.join(".spinduck/conf/spinduck.runtime.toml").is_file());
}

#[test]
fn should_refuse_sync_when_project_has_no_entry_declarations() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        root,
        "spinduck.toml",
        "[project]\nname = \"v\"\nkernel = \"1.5.5\"\n",
    );
    write(root, "sql/routines/pkg_a.sql", PACKAGE_X);
    let file = abs_file(&root.join("sql/routines/pkg_a.sql"));
    let (code, out) = compile_project_in_process(root, &["pkg_a.prc_x"], None, true, graph(&file));
    assert_eq!(code, EXIT_FAIL, "{out}");
    assert!(out.contains("[ENV-0030]"), "{out}");
    assert!(
        !root.join(".spinduck/conf").exists(),
        "没有 [[entry]] 声明不得落快照：运行态不能声称一个没被点名的可调用面"
    );
}

// ------------------------------------------------------------ issue #40 回归

const CODEWEB_TOML: &str = "[project]\n\
name = \"cw\"\n\
\n\
[analysis]\n\
paths = [\"sql/\"]\n\
\n\
[store]\n\
path = \".codeweb/store.bincode\"\n\
format = \"bincode\"\n";

const FULL_PROJECT_TOML: &str = r#"[project]
name = "abs-check"
kernel = "1.5.5"

[paths]
ddl = "sql/ddl"
routines = "sql/routines"
stubs = ["sql/stubs"]
rules = ["rules/spinduck-rules.toml"]
probes = "probes"
datasets = "cases/datasets"
baselines = "cases/baselines"
home = ".spinduck"

[cases]
include = ["cases/*.case.toml"]

[[entry]]
routine = "pkg_a.prc_x"
"#;

fn cli_in(cwd: &std::path::Path, args: &[&str]) -> (i32, String, String) {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_spinduck"));
    cmd.current_dir(cwd).args(args);
    for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("SPINDUCK_")) {
        cmd.env_remove(key);
    }
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("无法启动被测二进制 {e}"));
    (
        out.status.code().expect("子进程被信号终止"),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn assert_abs_clean(text: &str, label: &str) {
    let p = std::path::Path::new(text);
    assert!(p.is_absolute(), "{label} 必须是绝对路径：{text}");
    assert!(
        text != "." && !text.starts_with("./"),
        "{label} 不得为相对路径：{text}"
    );
    assert!(
        !p.components().any(|c| matches!(
            c,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )),
        "{label} 不得含 `.` 或 `..` 相对段：{text}"
    );
}

#[test]
fn should_absolutize_all_paths_when_syncing_with_dot_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let root = root.as_path();
    write(root, "spinduck.toml", FULL_PROJECT_TOML);
    write(root, "codeweb.toml", CODEWEB_TOML);
    write(root, "sql/routines/pkg_a.sql", PACKAGE_X);
    write(root, "sql/ddl/t.sql", "CREATE TABLE t(a INT);\n");
    write(
        root,
        "sql/stubs/s.sql",
        "CREATE OR REPLACE PACKAGE ps AS END;\n",
    );
    write(root, "rules/spinduck-rules.toml", "[functions]\n");
    write(
        root,
        "cases/a.case.toml",
        "[case]\nname = \"a\"\nkind = \"function\"\nroutine = \"pkg_a.prc_x\"\n\
         [[case.scenarios]]\nwhy = \"ok\"\nargs = []\n",
    );

    let (code, out, err) = cli_in(
        root,
        &["compile", "--dir", ".", "--sync-manifest", "--analyze"],
    );
    assert_eq!(err, "", "{err}");
    assert_eq!(code, EXIT_OK, "{out}");

    let snap_path = root.join(".spinduck/conf/spinduck.runtime.toml");
    let snap_text = std::fs::read_to_string(&snap_path).unwrap();
    let doc: toml::Value = toml::from_str(&snap_text).unwrap();

    let source = doc["runtime"]["source"].as_str().unwrap();
    assert_abs_clean(source, "runtime.source");
    assert_eq!(std::path::Path::new(source), root, "{snap_text}");

    for (key, expected) in [
        ("ddl", root.join("sql/ddl")),
        ("routines", root.join("sql/routines")),
        ("probes", root.join("probes")),
        ("datasets", root.join("cases/datasets")),
        ("baselines", root.join("cases/baselines")),
        ("home", root.join(".spinduck")),
    ] {
        let val = doc["paths"][key].as_str().unwrap();
        assert_abs_clean(val, &format!("paths.{key}"));
        assert_eq!(std::path::Path::new(val), expected, "{snap_text}");
    }
    for (key, expected) in [
        ("stubs", root.join("sql/stubs")),
        ("rules", root.join("rules/spinduck-rules.toml")),
    ] {
        let arr = doc["paths"][key].as_array().unwrap();
        assert_eq!(arr.len(), 1, "{key}: {snap_text}");
        let val = arr[0].as_str().unwrap();
        assert_abs_clean(val, &format!("paths.{key}[0]"));
        assert_eq!(std::path::Path::new(val), expected, "{snap_text}");
    }

    let includes = doc["cases"]["include"].as_array().unwrap();
    assert_eq!(includes.len(), 1, "{snap_text}");
    let inc = includes[0].as_str().unwrap();
    assert_abs_clean(inc, "cases.include[0]");
    assert_eq!(
        std::path::Path::new(inc),
        root.join("cases/*.case.toml"),
        "{snap_text}"
    );
}

#[test]
fn should_reload_and_resync_runtime_dir_from_relative_and_foreign_cwd() {
    let ws = tempfile::tempdir().unwrap();
    let ws_root = ws.path().canonicalize().unwrap();
    let proj = ws_root.join("proj");
    let elsewhere = ws_root.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();

    write(&proj, "spinduck.toml", FULL_PROJECT_TOML);
    write(&proj, "codeweb.toml", CODEWEB_TOML);
    write(&proj, "sql/routines/pkg_a.sql", PACKAGE_X);
    write(&proj, "sql/ddl/t.sql", "CREATE TABLE t(a INT);\n");
    write(&proj, "rules/spinduck-rules.toml", "[functions]\n");
    write(
        &proj,
        "cases/a.case.toml",
        "[case]\nname = \"a\"\nkind = \"function\"\nroutine = \"pkg_a.prc_x\"\n\
         [[case.scenarios]]\nwhy = \"ok\"\nargs = []\n",
    );

    // 从父目录用相对 --dir proj 同步运行态快照
    let (code1, out1, err1) = cli_in(
        &ws_root,
        &["compile", "--dir", "proj", "--sync-manifest", "--analyze"],
    );
    assert_eq!(err1, "", "{err1}");
    assert_eq!(code1, EXIT_OK, "{out1}");
    let home = proj.join(".spinduck");
    let snap_path = home.join("conf/spinduck.runtime.toml");
    let before = std::fs::read_to_string(&snap_path).unwrap();

    // 在项目目录内以相对 --dir .spinduck 重新加载并同步
    let (code2, out2, err2) = cli_in(&proj, &["compile", "--dir", ".spinduck", "--sync-manifest"]);
    assert_eq!(err2, "", "{err2}");
    assert_eq!(code2, EXIT_OK, "{out2}");
    let expected_line = format!(
        "manifest: {} (未改写：本目录即运行态快照)",
        snap_path.display()
    );
    assert!(
        out2.contains(&expected_line),
        "运行态目录不得回写且路径须准确：{out2}"
    );
    assert!(
        !out2.contains(".spinduck/./.spinduck")
            && !out2.contains(".spinduck/.spinduck")
            && !out2.contains(".spinduck/proj/.spinduck"),
        "不得出现嵌套 home 路径错位：{out2}"
    );
    assert_eq!(std::fs::read_to_string(&snap_path).unwrap(), before);

    // 切换到无关临时 cwd 后仍可从运行态目录自足加载并解析全部资产
    let (code3, out3, err3) = cli_in(
        &elsewhere,
        &[
            "compile",
            "--dir",
            home.to_str().unwrap(),
            "--sync-manifest",
        ],
    );
    assert_eq!(err3, "", "{err3}");
    assert_eq!(code3, EXIT_OK, "{out3}");
    assert!(
        out3.contains(&expected_line),
        "无关 cwd 下运行态目录须自足且路径准确：{out3}"
    );
    assert!(
        !out3.contains(".spinduck/./.spinduck")
            && !out3.contains(".spinduck/.spinduck")
            && !out3.contains(".spinduck/proj/.spinduck"),
        "{out3}"
    );

    let loaded = spinduck_core::project::ProjectConfig::load(&home).unwrap();
    assert_eq!(loaded.root, proj);
    assert_eq!(loaded.home_dir, home);
    assert_eq!(
        loaded.ddl_files().unwrap(),
        vec![proj.join("sql/ddl/t.sql")]
    );
    assert_eq!(
        loaded.routine_files().unwrap(),
        vec![proj.join("sql/routines/pkg_a.sql")]
    );
    assert_eq!(
        loaded.case_files().unwrap(),
        vec![proj.join("cases/a.case.toml")]
    );
}

#[test]
fn should_absolutize_nonexistent_and_glob_and_relative_case_includes() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp_root = tmp.path().canonicalize().unwrap();
    let proj = tmp_root.join("proj");
    write(
        &proj,
        "spinduck.toml",
        r#"[project]
name = "cases-check"
kernel = "1.5.5"

[cases]
include = [
  "cases/*.case.toml",
  "./sub/./*.case.toml",
  "missing/dir/*.case.toml",
  "../sibling/*.case.toml",
]

[[entry]]
routine = "pkg_a.prc_x"
"#,
    );
    write(&proj, "codeweb.toml", CODEWEB_TOML);
    write(&proj, "sql/routines/pkg_a.sql", PACKAGE_X);

    let (code, out, err) = cli_in(
        &proj,
        &["compile", "--dir", ".", "--sync-manifest", "--analyze"],
    );
    assert_eq!(err, "", "{err}");
    assert_eq!(code, EXIT_OK, "{out}");

    let snap_text =
        std::fs::read_to_string(proj.join(".spinduck/conf/spinduck.runtime.toml")).unwrap();
    let doc: toml::Value = toml::from_str(&snap_text).unwrap();
    let includes: Vec<&str> = doc["cases"]["include"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for (idx, inc) in includes.iter().enumerate() {
        assert_abs_clean(inc, &format!("cases.include[{idx}]"));
    }
    assert_eq!(
        includes
            .iter()
            .map(std::path::Path::new)
            .collect::<Vec<_>>(),
        vec![
            proj.join("cases/*.case.toml").as_path(),
            proj.join("sub/*.case.toml").as_path(),
            proj.join("missing/dir/*.case.toml").as_path(),
            tmp_root.join("sibling/*.case.toml").as_path(),
        ],
        "{snap_text}"
    );

    let loaded = spinduck_core::project::ProjectConfig::load(&proj.join(".spinduck")).unwrap();
    assert!(loaded.case_files().unwrap().is_empty());
}

#[test]
fn should_absolutize_paths_and_preserve_io_materialize_modes_with_dot_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let root = root.as_path();
    let toml = format!(
        "{FULL_PROJECT_TOML}\n[[io.materialize]]\ntable = \"MID_SPECIAL\"\nmode = \"insert_batch\"\n\n[[io.materialize]]\ntable = \"mid_fast\"\nmode = \"copy_stream\"\n"
    );
    write(root, "spinduck.toml", &toml);
    write(root, "codeweb.toml", CODEWEB_TOML);
    write(root, "sql/routines/pkg_a.sql", PACKAGE_X);
    write(root, "rules/spinduck-rules.toml", "[functions]\n");

    let (code, out, err) = cli_in(
        root,
        &["compile", "--dir", ".", "--sync-manifest", "--analyze"],
    );
    assert_eq!(err, "", "{err}");
    assert_eq!(code, EXIT_OK, "{out}");

    let snap_path = root.join(".spinduck/conf/spinduck.runtime.toml");
    let doc: toml::Value = toml::from_str(&std::fs::read_to_string(&snap_path).unwrap()).unwrap();
    let source = doc["runtime"]["source"].as_str().unwrap();
    assert_abs_clean(source, "runtime.source");
    assert_eq!(std::path::Path::new(source), root);

    let loaded = spinduck_core::project::ProjectConfig::load(&root.join(".spinduck")).unwrap();
    assert_eq!(loaded.root, root);
    assert_eq!(
        loaded.materialize_mode("mid_special"),
        spinduck_core::io::MaterializeMode::InsertBatch
    );
    assert_eq!(
        loaded.materialize_mode("mid_fast"),
        spinduck_core::io::MaterializeMode::CopyStream
    );
}
