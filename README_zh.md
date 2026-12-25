# LogFilter

[![crates.io](https://img.shields.io/crates/v/logfilter.svg?logo=rust)](https://crates.io/crates/logfilter)
[![CI](https://github.com/laomou/LogFilter/actions/workflows/ci.yml/badge.svg)](https://github.com/laomou/LogFilter/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

[English](README.md)

LogFilter 是一款用 Rust 和 egui 开发的桌面端日志查看与过滤工具，内置 Android（通过 adb 的 logcat）与 HarmonyOS（通过 hdc 的 hilog）支持，并可通过配置接入其他平台和连接器。它专注于打开大型日志文件、流式显示设备输出，以及按级别、进程、线程、标签和消息文本快速筛选日志。

## 功能特性

- 打开本地日志文件，支持拖放和最近文件历史。
- 大型 UTF-8 日志根据预计内存自动切换到稀疏磁盘索引和按 RAM 自适应的分页浏览，
  无需把完整文件载入内存。
- 通过可配置的传输方式流式获取设备日志，支持选择平台、设备和命令预设。
- 设备原始输出自动录制到磁盘，界面只保留有容量限制的预览缓存。
- 解析常见 Android logcat 格式（`threadtime`、`time`、`brief`、内核）、HarmonyOS `hilog`，以及通过命名捕获正则定义的自定义格式。
- 按日志级别、PID、TID、标签、消息文本、书签和错误进行过滤。
- 独立于过滤条件的高亮关键词标记。
- 双击行切换书签，通过右侧指示器快速导航。
- 将当前过滤结果保存为带时间戳的文本文件。
- 自定义可见列、字体大小、表格字体、界面语言、颜色、编码、平台、命令和设备传输方式。
- 支持英文和中文界面。

## 设备录制与文件导出

每次运行或重启采集都会在用户数据目录下的 `logs/` 中创建新的时间戳 `.log` 文件
（例如 Linux 的 `~/.local/share/logfilter/logs`、Windows 的
`%LOCALAPPDATA%\logfilter\logs`）。
这是持久文件，不是临时文件；清空预览和退出程序都不会删除它。GUI 同时显示
`logs` 目录和当前文件的完整路径。

原始 stdout 字节先写入磁盘，预览再从文件读取。过滤和绘制不会阻塞录制线程。
暂停时仍会排空设备管道，但暂停期间收到的日志不会写入文件，也不会额外提示。
恢复时会跳过暂停期间未结束行的剩余内容；如果暂停前已保存半行，会在下一条
保存的日志前补一个换行符，避免两条日志拼接。
Clear 从当前录制位置重新开始预览，完整录制文件保持不变。缓存到达
预算后淘汰较早的预览行及其内存书签；预览落后时，积压保留在磁盘并显示积压大小。
超过 1 MiB 的单行仅从预览中略去并显示计数，原始录制仍保留完整内容。

“文件”菜单提供 **导出过滤结果**：按当前过滤条件快照扫描全部录制历史，包含已经
淘汰的预览行。匹配行按原始字节复制，保留原有换行符、无效 UTF-8 字节，以及首行
匹配时的 BOM。原始单行超过 64 MiB 会报告导出失败，原始 `.log` 文件仍保持完整。
书签只存在于当前预览中，因此“仅书签”模式导出当前缓存里的书签行，输出解码后的
UTF-8 文本并使用 LF 换行。本地文件的导出同样区分模式：分页模式保留匹配行的原始
字节，内存模式输出解码后的 UTF-8 文本并使用 LF 换行。Ctrl/Cmd+S 使用相同逻辑。

导出在后台使用有限缓冲区完成，后续追加日志或修改过滤条件不会改变本次快照。
磁盘写入、flush 或同步失败会停止录制并显示错误，已写入的部分文件会保留。
Stop 在后台完成收尾，正常退出会等待录制文件同步完成。写入过程中周期同步，
突然断电仍可能丢失尚未同步的数据；磁盘容量和写入速度也有上限。

默认至少保留 1 GiB 磁盘空间；达到该条件会停止采集并报错，已有文件保持不变。
LogFilter 不会静默删除或覆盖历史录制文件。

也可以在配置文件中设置：

```toml
[recording]
cache_mib = 0 # 自动；也可设置为 2048 等数值
min_free_mib = 1024
```

自动缓存预算取现有日志内存预算的五分之一（能查询可用内存的平台上约为可用内存
的 10%），默认最高 2 GiB；手动设置仍受总日志内存预算限制。

## 安装

用 Cargo 安装最新发布版（需要 Rust 工具链）：

```sh
cargo install logfilter
```

或从 [releases 页面](https://github.com/laomou/LogFilter/releases) 下载 Windows / Linux 预编译程序，或包含 `.app` 的 macOS 压缩包。

> **macOS 提示：** 发布包中的 `.app` 使用本地 ad-hoc 签名，未经过 Apple 公证（Notarization）。首次打开时请右键 `LogFilter.app` → **打开**，或先执行 `xattr -dr com.apple.quarantine /path/to/LogFilter.app`。

## 构建

安装最新的 Rust 工具链，然后运行：

```sh
cargo build
```

构建优化的发布版本：

```sh
cargo build --release
```

可执行文件位于 `target/release/` 目录下。

## 运行

启动应用：

```sh
cargo run
```

启动时直接打开日志文件：

```sh
cargo run -- 路径/到/日志.txt
```

你也可以通过文件菜单打开文件，或将文件拖放到窗口上。

### 大文件分页浏览

小于 256 MiB 的文件正常完整加载。256 MiB～4 GiB 的文件会抽样文件开头和结尾各 256 KiB，
根据原始字节、预计行数、每行结构／索引开销和 25% 安全余量估算完整解析内存；
行数估算采用抽样区域中较小的平均行长，使判定更偏向分页，但这仍是启发式估算，
并不能保证每次内存加载都能放得下。预计成本超过日志内存预算的 60% 时进入分页。
达到 4 GiB 的文件强制分页。

分页模式在后台扫描文件，为每页保存一个字节偏移检查点。解析行的内存预算为
日志内存预算的一半，限制在 32 MiB～8 GiB。抽样会选出 20,000～5,000,000 行的
每页行数上限；每页同时受字节预算约束，计入无效 UTF-8 的替换膨胀及行和索引开销。
长行会让页面容纳的行数减少，后续行仍可连续翻页查看。索引内存随页数增长，
无需为每行保存偏移。页面逐步可用，跳转通过检查点定位原始行号。
切换页面或过滤条件会取消旧读取，同一文件每次只进行一个页面读取，
读取期间保留当前显示页。

查找、排除、级别、PID、TID 和标签过滤会在后台扫描完整文件，并建立独立的稀疏
匹配索引。过滤后的页面保留原始文件行号。没有启用全局过滤时，跳转使用原始行号。
过滤导出会按当前过滤条件快照流式扫描完整文件。书签按原始行号保留，翻页不会丢失；
“仅书签”导出包含当前文件所有页的书签，并同时应用其他过滤条件。重新打开或清空文件会清除书签。
列选择器计数和书签标记只描述当前页；选择某个列值后，该值仍会作为全文件过滤条件。

分页模式目前仅支持 UTF-8。文件按快照处理；索引后文件发生变化时需要重新打开。
翻页和导出均会在读取前后校验打开时的快照；导出失败会移除不完整的输出文件。
源文件单行超过 64 MiB 或页面内存预算时会明确报错。预算约束的是解析数据的估算
内存，界面渲染、索引和有界读写缓冲区还会占用额外内存。

## 设备流式日志

LogFilter 严格按所选平台配置的命令和传输方式执行。内置默认值包含 Android
logcat 预设和 HarmonyOS hilog 预设，但配置中可以定义任意连接器可执行文件和
命令。`bin` 使用裸名称时，在所有平台上都通过 `PATH` 查找；需要指定
可执行文件时请填写绝对路径。运行时不会按连接器类型自动发现路径、改写命令或回退。

## HarmonyOS 日志兼容性

内置 HDC 命令显式包含 `shell`，因为命令需要在设备上执行。`hilog` 与
`hilogcat` 是可分别选择的预设；生产环境严格按配置执行命令，不会自动回退或
改写 shell。两个域预设按子系统过滤：`0x2F00`（Security，系统安全）与
`0x2D00`（DFX，调测框架），名称取自 OpenHarmony hilog 官方域表。

默认流式预设刻意不带 `-r`：按官方 hilog 源码，`-r` 会清空设备日志缓冲区并退出，
等于把正在采集的日志删掉。旧配置不会在加载时自动改写；请手动将保存的 `-r`
预设替换为安全等价命令。

内置 hdc 传输会将 **stdout** 中的 `[Fail] …` 行识别为协议错误：不写入任何数据，
并报告失败，而不是当成普通的“会话结束”。

## 过滤功能

主要的查找、排除和高亮输入框支持以 `|` 分隔的多个关键词。匹配时忽略大小写。每个输入框都有启用复选框；禁用时保留文本但不参与过滤。未保存的启用标志默认为关闭。

- **查找**：保留消息中包含任一关键词的行。
- **排除**：排除消息中包含任一关键词的行。
- **高亮**：在视觉上标记匹配的文本，不影响过滤结果集。
- 级别、PID、线程和标签的列头可以打开选择器面板，进行基于值的过滤。
- 按住 Alt 点击标签单元格可以仅显示该标签。

## 配置

配置文件保存在平台对应的配置目录中：

- **Linux**：`~/.config/logfilter/config.toml`
- **Windows**：`%APPDATA%/logfilter/config/config.toml`
- **macOS**：`~/Library/Application Support/logfilter/config.toml`

自定义字体可以放入配置目录下的 `fonts` 子目录。应用在启动时加载 `.ttf`、`.otf`、`.ttc` 和 `.otc` 文件，并在 格式 > 字体 菜单中列出。

### 视图设置

视图设置中的有限选项使用类型约束：`lang` 接受 `auto`、`en` 或 `zh`；
`theme` 接受 `light` 或 `dark`；`encoding` 接受 `utf-8` 或 `local`。
其他值会被拒绝，而不是静默回退。

行号显示在固定的查看器侧栏中，不再是可配置的表格列。列宽按列名保存，命令的 `columns`
数组仍负责显示顺序，`[view.columns]` 只保存宽度覆盖项。缺失的宽度使用内置默认值，
自定义字段默认宽度为 120 像素。旧版位置数组仍可在加载时读取，并在下次保存时改写为
命名表；旧数组中的行号宽度会被忽略。

```toml
[view]
lang = "zh"
theme = "dark"
encoding = "utf-8"

[view.columns]
message = 720.0
custom_field = 180.0
```

### 平台、命令与传输

完整默认值见仓库根目录的 [config.default.toml](config.default.toml)，程序将它作为内置默认规则来源，
并生成只包含覆盖项和非默认设置的紧凑 `config.toml`。未修改的内置平台与传输会被省略，加载时自动补齐；
修改过的内置项和自定义项仍会显式保存。`device.transport` 由所选平台推导，不再写入配置文件。
首次使用可以不创建配置，也可以复制上述默认值；已有配置只合并或编辑相关段，勿覆盖其他设置。
**退出程序后编辑，重启生效**：没有实时重载，运行中的自动保存可能覆盖外部修改。

平台与连接器都由配置描述。新增设备生态通常只需修改配置：`[transport.NAME]` 说明如何枚举设备和
启动命令，`[platform.NAME]` 拥有一个或多个命令。每个命令独立配置 `cmd`、`columns` 和有序
`patterns`。以下缩减示例使用真实的第三方命令
[`tidevice`](https://github.com/alibaba/tidevice) 流式读取 iOS 系统日志。请先安装并配对工具；
其上游项目目前已暂停维护，并注明不支持 iOS 17。不要重复声明已有段：

```toml
[transport.tidevice]
bin = "tidevice"
args = []
list_args = ["list", "--one"]
device_flag = "-u"
list_format = "lines"
stdout_error_prefixes = []
list_ignore_prefixes = []

[platform.ios]
name = "iOS"
transport = "tidevice"

[[platform.ios.commands]]
cmd = "syslog"
columns = ["message"]
patterns = ['^(?P<message>.*)$']
```

- `transport.bin` 是可执行文件。固定参数 `transport.args` 放在设备选择器之前；`list_args`
  用于枚举设备，`device_flag` 放在所选设备序列号之前。`list_format` 为 `table`（adb 等
  序列号/状态表）或 `lines`（每行一个设备 ID）。`stdout_error_prefixes` 与
  `list_ignore_prefixes` 处理连接器特有的状态行。
- `platform.name` 是显示名称，`platform.transport` 引用一个传输键。命令字符串按 shell 引号
  规则拆成参数，但不通过 shell 执行，因此不要重复写传输可执行文件。默认 HDC 命令显式包含
  `shell`，因为它们要在设备上执行。
- `enabled` 默认为 `true`。在内置命令上设置 `enabled = false` 可禁用它而不删除定义；
  禁用项仍保留在配置中，但不能被选择或执行。内置命令的 `columns` 或 `patterns` 留空时会继承
  对应默认值；自定义命令必须自行填写。
- `columns` 指定列名和显示顺序。`(?P<host>...)` 等命名捕获填入同名列；未捕获的列留空。
  标准名称是 `date`、`time`、`pid`、`tid`、`uid`、`level`、`tag`、`message`；
  也接受旧名 `lv`/`msg`。列名使用 ASCII 字母、数字和下划线，不能以数字开头，不能重复；
  `line` 和 `bookmark` 由查看器保留。
- `patterns` 按数组顺序匹配，第一条成功即停止；一行一条正则。都不匹配时保留整行原文作为消息。
  `level` 识别 `I/INFO`、`W/WARN`、`E/ERROR` 等常见缩写和名称，以及数字 syslog 优先级。
  查找/排除使用 `message`；现有 PID/TID/标签过滤保留。其他自定义字段支持显示和复制，
  暂不增加通用字段过滤器。
- 工具栏始终选择一个具体平台和命令，只使用该命令的正则和列；连接器由
  `platform.transport` 决定。不存在跨平台的自动格式回退。保存的平台缺失或不存在时，
  默认回退到 Android；没有 Android 时使用第一个配置的平台。打开本地文件使用所选解析器，
  不执行命令，也不连接设备。
- 切换平台或命令会重新读取本地文件或重新播放录制预览，重置行选择、书签和列值过滤；
  不会重启设备采集，也不会修改录制文件。分页和录制导出保留本次解析规则快照。
- 列配置错误会在工具栏显示具体平台和原因，不会静默删除配置中的规则。
- 加载时，同一平台内重复的 `cmd`、未知的传输引用，以及启用命令中的无效正则会使配置不可读。
  本次运行改用内置默认值，并在用户显式替换文件前阻止自动保存；替换时会先备份原配置。
- 不再导入旧版 `LogFilter*.ini` 文件。已移除的 `device.adb_commands`、
  `device.hdc_commands`、`device.adb_path`、`device.hdc_path` 和
  `view.columns_visible` 字段会被忽略。旧版顶层平台表也会被忽略，请改用
  `[platform.NAME]`。删除旧配置并重启即可使用当前默认值重新生成配置。缺失的内置项
  会自动补齐，不覆盖已编辑的命令或正则。

## 开发

运行测试套件：

```sh
cargo test
```

检查代码格式：

```sh
cargo fmt --check
```

使用 `RUST_LOG` 环境变量启用追踪日志，例如：

```sh
RUST_LOG=logfilter=debug cargo run
```

## 许可协议

Apache-2.0，详见 [LICENSE](LICENSE)。
