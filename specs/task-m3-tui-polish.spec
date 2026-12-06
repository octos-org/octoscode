spec: task
name: "M3 60fps TUI、增量高亮、词级 Diff、Grapheme Composer 与模糊搜索"
inherits: project
tags: [tui, composer, search, diff, highlight, keymap]
depends: []
estimate: 2d
---

## 意图

升级终端交互体验：60fps 流式轮询、行级检查点增量语法高亮（2,000 行上限）、
词级行内 Diff 与横向平移（unified 与 side-by-side 均支持）、Grapheme 安全光标与
会话隔离的撤销/重做及 kill ring、可配置 `keymap.toml` + `Ctrl+X` leader 键、
模糊命令面板 (`Ctrl+P` / `Ctrl+X p`)、反向历史搜索 (`Ctrl+R`)、会话内搜索 (`Ctrl+X f`)、
以及 `@file#L10-20` 模糊文件引用（保持浅层文件优先的 BFS + `.gitignore` 扫描）。

## 完成条件

场景: 命令行面板在草稿非空时保留草稿并独占输入
  测试: m3_codex_remediation_palette_search_paste_keymap_and_undo
  假设 composer 中已有草稿文本，用户打开命令面板
  当 用户输入过滤字符或按 Esc
  那么 过滤词进入面板搜索框且原草稿保持不变

场景: 空闲内联视口为激活的搜索浮层预留足够行数
  测试: m3_codex_remediation_palette_search_paste_keymap_and_undo
  假设 空闲会话无 live tail，用户按 Ctrl+R 打开反向历史搜索
  当 计算 live_ui_height 并渲染历史搜索浮层（含超过 6 条结果并向下选择末项）
  那么 视口预留至少 3 行且选中的末项滚动进入可见窗口

场景: 审批/提问弹窗优先级高于激活的搜索条且粘贴路由到搜索框
  测试: m3_codex_remediation_palette_search_paste_keymap_and_undo
  假设 反向历史搜索或文本搜索激活时收到待处理审批弹窗，或用户粘贴文本
  当 弹窗可见时按键归弹窗处理；无弹窗时粘贴进入搜索框查询词

场景: 撤销历史按会话隔离并覆盖折叠粘贴删除与 Vim 行/词删除
  测试: m3_codex_remediation_palette_search_paste_keymap_and_undo
  假设 在会话 A 中粘贴折叠块并删除，或编辑后切到会话 B
  当 撤销操作在会话 A 中可恢复被删内容，且在会话 B 中不会恢复会话 A 的草稿

场景: 自定义 keymap.toml 快捷键绑定与 `@file#L10-20` 井号保留
  测试: m3_codex_remediation_palette_search_paste_keymap_and_undo
  假设 `keymap.toml` 将 `command_palette` 改绑为 `ctrl+k`，或文件选择器输入 `main#L10-20`
  当 按 Ctrl+K 直接打开命令面板；选择文件插入 `@src/main.rs#L10-20 `

场景: 并排 Diff 横向平移先于单元格截断且宽字符边界不越界泄露
  测试: horizontal_slice_stops_all_spans_when_wide_glyph_does_not_fit
  假设 并排 Diff 中存在超出单元格宽度的长行或宽字符跨越右边界
  当 向右平移时揭示被隐藏的尾部内容，且截断不会跳过宽字符拼接后续 span

场景: 浅层根目录文件在深层巨型目录存在时仍优先保留
  测试: scan_preserves_shallow_root_files_even_with_huge_sibling_subtree
  假设 某字母序靠前的子目录文件数超过上限，而根目录存在 `zzz_root.rs`
  当 执行 `scan_workspace_files`
  那么 `zzz_root.rs` 仍在扫描结果中
