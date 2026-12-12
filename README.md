# iCanRead

基于 Rust、GPUI Kit 和 `can-dbc` 的 CAN 日志分析桌面工具。

加载 DBC 文件后，iCanRead 可以解析 CAN 日志、恢复信号物理值，并以曲线、包络、蜡烛图和表格查看信号随时间的变化。

## 功能

- 解析 DBC 文件并提取信号目录
- 支持多日志文件和多通道日志合并
- 支持信号搜索、显示/隐藏、排序与删除
- 支持多视图标签页
- 图线视图：
  - 原始曲线
  - 分钟包络图
  - 小时蜡烛图，并叠加均值折线
  - Ctrl + 鼠标滚轮缩放时间轴
  - 鼠标拖拽平移时间轴
  - 多图联动 hover
- 表格视图：
  - 虚拟滚动
  - 支持完整或部分时间搜索，例如 `18:30`
  - 点击表格行可跳转图表对应时间
- Hover 显示完整日期时间
- 日志头有采集起始时间时显示真实日期时间；没有时使用相对时间

## 支持的日志格式

- `.asc`：Vector ASCII 日志
- `.trc`：PEAK TRC 日志
- `.blf`：Vector Binary Logging Format
- `.asc.gz` / `.trc.gz` / `.blf.gz`
- `.zip`：包含上述日志的压缩包

日志头中的起始时间支持：

- ASC `date ...`
- TRC `$STARTTIME`
- BLF `SYSTEMTIME`

日志中的时间按记录的 wall-clock 时间显示；文件头通常不包含时区，因此不会进行时区换算。

## 环境要求

- Rust 1.92 或更新版本
- Windows 10 或更新版本
- Visual Studio 2022 Build Tools，需包含 “Desktop development with C++”
- 构建终端中可运行 `cmake --version`

项目使用 GPUI Kit `0.12.0` 的 `gpui-fast` 后端。

## 构建与运行

```bash
cargo build --release
cargo run --release
```

运行测试：

```bash
cargo test
```

## 基本用法

1. 点击“读取 DBC”选择 `.dbc` 文件
2. 点击“读取日志”选择一个或多个日志文件
3. 点击“解析”
4. 解析完成后会自动创建图线视图
5. 在左侧信号树中勾选信号进行绘图
6. 点击“新建表格视图”可创建与图线视图联动的表格

时间轴会根据缩放范围自动切换：

- 短时间范围：原始曲线，显示毫秒
- 中等时间范围：分钟包络
- 长时间范围：小时蜡烛图

## 项目结构

```text
src/
├── main.rs           程序入口
├── ui.rs             UI 入口、应用状态与主界面
├── ui/
│   ├── chart.rs      图线视图、缩放和平移
│   └── table.rs      表格视图、搜索和跳转
├── synced_chart.rs   图表联动与均值折线层
├── decode.rs         DBC 解码、扫描和聚合
├── readers/          ASC / TRC / BLF 读取器
├── time.rs           时间解析与格式化
├── frame.rs          CAN 帧模型
├── dbc.rs            DBC 编码处理
└── error.rs          错误类型
```

