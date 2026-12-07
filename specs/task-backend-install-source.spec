spec: task
name: "Core 服务端的 Homebrew 与 npm 安装来源"
inherits: project
tags: [backend, install]
---

## 意图

有配套的预编译 Core 包时，沿用按版本下载的路径。平台没有配套包时，默认 Homebrew formula 来自 Core 仓库。安装失败时给出配套版本的发布页，用户可获取二进制或同一版本的源码。

## 完成条件

场景: Homebrew 安装 Core
  测试: installer_plan_uses_the_core_tap_before_installing
  假设 平台缺少配套包且 Homebrew 可用
  当 用户使用默认 formula
  那么 先用 Core 仓库 URL 添加 octos-org/octos tap，再安装 octos-org/octos/octos
  并且 用户指定其他 formula 时直接安装该 formula

场景: 保留 npm 回退
  测试: installer_plan_preserves_npm_fallback_and_overrides
  假设 平台缺少配套包且 Homebrew 不可用
  当 npm 可用
  那么 安装指定的 Core 包，默认包名为 @octos-org/octos
  并且 两种包管理器都不可用时不执行安装命令

场景: 已装版本过旧时给出恢复途径
  测试: outdated_backend_points_to_the_matching_core_release
  假设 本机 Core 版本低于客户端要求
  当 启动失败
  那么 错误提示包含配套 Core 版本的发布页
