---
title: 快速上手
linkTitle: 快速上手
description: 构建 SpinDuck CLI，完成一次语料编译体检，并了解子命令。
icon: fa-solid fa-rocket
weight: 10
---

## 安装或构建 {#build}

`v0.4.0` 的预编译产物附在 GitHub Release 上（Linux x86_64、Linux aarch64、Windows x86_64；范围见[能力与限制]({{< relref "capabilities" >}})），以 `--features cli,gauss` 构建。

从源码构建时，先初始化解析器子模块（path 依赖），再在 `spinduck/` 目录使用 stable Rust：

```bash
git submodule update --init lib/ogsql-parser
cd spinduck
cargo build --features cli
./target/debug/spinduck version
```

`--features gauss` 追加 GaussDB 连接器（git 依赖 `rust-opengauss`，`rev` 钉死）。DuckDB 内核锚定为 1.5.5（`duckdb` crate `=1.10505.0`，bundled 静态链接）。`codeweb v0.9.11` 已进程内嵌入，不再需要外部 `codeweb` CLI。

## 子命令 {#subcommands}

`spinduck` 共 12 个子命令（见 `spinduck/src/cli/args/mod.rs`）：`version`、`help`、`compile`、`rules probe`、`explain`、`materialize`、`sync`、`deploy`、`query`、`compare`、`batch`、`call`。

## 编译体检 {#compile}

仓库内语料可直接复现：

```bash
./target/debug/spinduck compile ../golden/case_corpus_purchase/sql
```

136 文件考题基线位于私有 `lib/fastaas` 子模块，需单独初始化和访问权限，不属于普通 clone 的可见范围。

## 数据通路 {#data}

GaussDB 数据经 `materialize` 物化进 DuckDB，由引擎处理，再按需经 `sync` 回写。连接口令使用 `SPINDUCK_OG_*` 环境变量，不进入命令行。当前连接为明文（`NoTls`）。物化通道、回写模式，以及哪些环节尚未在真实 GaussDB 实例上验证，见[能力与限制]({{< relref "capabilities" >}})。

## 文档站点 {#docs-site}

本目录是 Hugo / Oink 站点，配置与同组项目一致：Hugo 0.171.0、Go 1.27.4、Oink v1.8.0。

```bash
cd docs
go mod download
hugo server
hugo --cleanDestinationDir --gc --minify
```

`go mod download` 与完整构建需要可访问 Go module proxy 的环境。
