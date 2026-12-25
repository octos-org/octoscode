spec: task
name: "Octos 3 服务端安装来源"
inherits: project
tags: [backend, install]
---

## 意图

按固定标签下载配套的 Octos 3 预编译包。没有对应产物时给出源码和远程连接说明，避免从包管理器自动安装旧版本。

## 完成条件

场景: 首次安装使用配套的 Octos 3.0 发行包
  测试: octos_release_pin_is_a_tag
  假设 平台有预编译包且没有覆盖下载标签
  当 客户端按标签下载并读取本机版本
  那么 配套标签是 v 开头的语义版本，3.0.0-rc.1 的数字部分满足本机最低版本
  并且 本机 2.x 版本低于最低要求，提示升级并保留已有安装

场景: 四种发布平台使用各自的二进制包
  测试: supported_targets_select_their_octos_3_bundles
  当 客户端按平台和处理器选择 Octos 3 服务端
  那么 Windows x64 使用 zip，macOS arm64 和 Linux x64、arm64 使用对应的 tar.gz

场景: 无对应预编译包
  测试: unsupported_target_points_to_the_matching_server_source
  当 当前平台不在发行包列表中
  那么 提示目标架构、配套版本的源码和 --endpoint 连接方式

场景: 已装版本过旧时给出恢复途径
  测试: outdated_backend_points_to_the_matching_core_release
  假设 本机 Core 版本低于客户端要求
  当 启动失败
  那么 错误提示包含配套 Core 版本的发布页
