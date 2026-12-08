# UI 实现与功能回归报告

## 范围

按照 [已批准的 UI 规范](<logfilter-ui-spec.md>)，基于 origin/main 的独立 worktree 实现。实施期间已同步后来合并的主线修复；相对最新 main 的 PR 差异不包含采集进程树修复，也没有改写日志引擎、采集状态机或持久化配置契约。

- 宽屏合并为两行工具栏；窄屏恢复两行筛选区，采集/导航按实际尺寸换行。
- 采集控件按语义分组，预先测量/保留组宽，避免设备控件越界。
- 新增 Message 右键“查看完整日志”，保留单条记录快照、完整换行及可选择文字。
- 双击仍切换书签，多选和原有复制菜单不变；窗口关闭/Esc 不改变主表选择。
- 增加跳转按钮及非法行号反馈；标记轨道适配主题，悬停说明左右槽。
- 表头保持单行，窄列悬停可看完整字段名；保留用户字号、列宽和级别颜色。

## 测试与修复循环

实际执行了多轮 UI 事件测试和全量回归。发现后已修复并重测：

1. 完整日志窗口的“关闭”按钮在子布局中未关闭顶层窗口：改成显式关闭状态。
2. 窄屏设备组超出窗口右侧：按测量尺寸预留整个组，再进行换行。
3. 完整日志元数据缺失解析后的 level 和 viewer 行号：复用表格 cell_text 契约。
4. 窄列表头换成多行，挤占日志空间：单行截断并增加完整名称悬停提示。
5. 新测试误用 label 查询 ComboBox 的 value：改成按 value 查询，保留越界断言。
6. 原生截图用到了 egui 旧版 ColorImage 字段/API：改成 pixels() / resolution()。
7. CI 中既有窗口关闭测试假设第一帧后收尾队列必须非空，后台快速完成时误报失败。通过延后一次 UI poll 复现同一断言；改为验证“未收尾完成不得退出”和“最终成功完成”的真实契约，包含首次及稍后调度点，连续 20 次通过。没有修改采集收尾实现。

新增行为测试覆盖：右键命中记录与多选隔离、Esc 与关闭按钮、页/缓存替换后快照稳定、源代际切换关闭、行号按钮与非法输入、宽窄布局、设备/刷新控件边界、Highlight 不触发 refilter、不清空选择，以及元数据/复制整行契约。

## 最后一次本地结果

| 检查 | 结果 |
|---|---|
| cargo fmt --check | 通过 |
| cargo clippy --offline --all-targets --all-features -- -D warnings | 通过 |
| UI 事件回归 | 70 passed，0 failed；截图测试单独运行 |
| 全量沙箱可运行回归 | 437 passed，0 failed，7 ignored，1 filtered out |
| 原生截图测试 | 1 passed，生成四张截图 |
| 系统中文及全角字体测试 | 1 passed |

**环境限制：**既有 atomic_output::tests::write_flush_and_sync_failures_preserve_destination_and_clean_up 使用 /dev/full、/dev/null 注入磁盘写入错误。当前沙箱拒绝这些设备的写权限，初次完整运行返回 PermissionDenied。这不是 UI 断言失败；没有修改、删除或默认跳过该测试。以下本地回归命令显式排除这一项；常规 CI 的 cargo test 仍会执行它。不能据本报告声称所有平台、真实 Android/HarmonyOS 设备或所有极端配置都已验证。

## 重现

从 worktree 根目录执行：

```sh
cargo fmt --check
cargo clippy --offline --all-targets --all-features -- -D warnings
cargo test --offline app::ui_tests::
cargo test --offline -- --skip atomic_output::tests::write_flush_and_sync_failures_preserve_destination_and_clean_up
cargo test --offline system_font_provider_fills_chinese_and_fullwidth_glyphs -- --ignored
xvfb-run -a -s "-screen 0 1600x1000x24" cargo test --offline capture_ui_screenshots -- --ignored --test-threads=1
```

没有设备权限限制的环境可直接执行 cargo test，不传 --skip。

## 实际界面截图

截图来自 Linux + Xvfb + eframe 原生 OpenGL 渲染器，不是线框图或图片拼接。使用确定性的测试日志/设备名称作为 UI fixture，未声称连接了真实 Pixel 8。颜色使用仓库默认配置，未为了截图覆盖用户级别颜色。

- [宽屏深色：1536 × 900](<screenshots/wide-dark.png>)
- [宽屏浅色：1536 × 900](<screenshots/wide-light.png>)
- [窄屏深色：650 × 720](<screenshots/narrow-dark.png>)
- [完整日志窗口](<screenshots/full-log-dark.png>)
