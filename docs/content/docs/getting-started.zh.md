---
title: 快速上手
linkTitle: 快速上手
description: 构建 SpinDuck CLI，并完成一次语料编译体检。
icon: fa-solid fa-rocket
weight: 10
---

## 环境与构建 {#build}

在 `spinduck/` 目录使用 stable Rust 构建。仓库提供依赖缓存目录：

```bash
cd spinduck
export CARGO_HOME=../.cargo-home
cargo build --features cli
./target/debug/spinduck version
```

`--features gauss` 追加 GaussDB 连接器。DuckDB 内核锚定为 1.5.5（`duckdb` crate `=1.10505.0`，bundled 静态链接）。

## 编译体检 {#compile}

仓库内语料可直接复现：

```bash
./target/debug/spinduck compile ../golden/case_corpus_purchase/sql
```

136 文件考题基线位于私有 `lib/fastaas` 子模块，需单独初始化和访问权限，不属于普通 clone 的可见范围。

## 数据通路 {#data}

GaussDB 只读物化进 DuckDB，执行后回写 GaussDB。连接口令使用 `SPINDUCK_OG_*` 环境变量，不进入命令行。

## 文档站点 {#docs-site}

本目录是 Hugo / Oink 站点，配置与同组项目一致：Hugo 0.171.0、Go 1.27.4、Oink v1.8.0。

```bash
cd docs
go mod download
hugo server
hugo --cleanDestinationDir --gc --minify
```

`go mod download` 与完整构建需要可访问 Go module proxy 的环境。
