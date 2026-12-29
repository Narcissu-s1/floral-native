# 花笺原生程序 · 黑盒交互验收工具

本目录是 floral-native 专用交互验收工具，独立于产品与 `qa/` 采样工具，只通过
**定向 Win32 消息**操作**自己从指定路径启动**的 `floral-native.exe` 的 HWND。

## 设计边界

- **只操作自己启动的进程**：启动后记录 PID、镜像路径与创建时间；向任何 HWND 发送
  消息前都核对 `GetWindowThreadProcessId == 启动 PID`，不匹配立即抛
  `TargetProcessError`，绝不发送。
- **不使用全局键鼠**：不调用 `SendInput` / `keybd_event` / `mouse_event` / `SetCursorPos`；
  快捷便签通过向宿主隐藏窗口定向投递 `WM_HOTKEY` 触发，关闭通过定向 `WM_CLOSE`。
- **不操作剪贴板、不改注册表、不访问个人库**：每次场景在系统临时目录新建唯一工作区，
  预置 `config.json` 与 `metadata.json`，通过 `FLORAL_NOTEPAPER_CONFIG_DIR` /
  `FLORAL_NOTEPAPER_DATA_DIR` 绑定；所有读写路径都校验位于本次工作根目录内。
- **不终止无关进程**：退出清理只结束本工具启动的那个 PID（先尝试定向退出流程，
  超时再 `terminate`），不枚举或触碰其他进程。
- **只读源码**：`harness/contract.py` 只读扫描 `src/` 下 Rust 源码，提取真实存在的
  窗口类名、自定义消息、热键 ID、托盘命令、CLI 参数与按钮 ID；源码里没有的接口，
  对应场景返回 `blocked` 并写明 `interface_gap`，不伪造通过。

## 目录结构

```
ui-tests/
├── run.py                  命令行入口
├── README.md               本说明
└── harness/
    ├── win32.py            ctypes 封装：枚举、定向消息、进程/资源采样（含 PID 校验）
    ├── workspace.py        合成隔离工作区（临时目录、config/metadata、外部文件、清理）
    ├── driver.py           启动/身份核对/窗口发现/定向消息/采样/退出清理
    ├── contract.py         只读扫描 src/*.rs 提取界面与消息契约
    ├── profile.py          契约 + 默认值 → 窗口分类与控件查找
    ├── metrics.py          资源采样适配（优先复用 qa/qa_win.py 与 qa/samples.py）
    ├── scenarios.py        8 个交互验收场景
    ├── report.py           JSON / Markdown / summary 报告
    ├── selfcheck.py        离线自检（默认不启动任何窗口）
    └── cli.py              参数解析、执行与退出码
```

## 调用命令

在 `floral-native/` 目录下执行：

```bat
:: 列出全部场景
python ui-tests\run.py --list

:: 纯离线自检（不启动任何桌面程序，不创建窗口）
python ui-tests\run.py --self-test

:: 可选链路自检：启动一个最小合成 WinForms 窗口，验证定向消息与 900ms 磁盘核对
:: （会短暂弹出合成窗口，由使用者显式选择是否运行）
python ui-tests\run.py --self-test-gui

:: 单选场景
python ui-tests\run.py --exe target\release\floral-native.exe --scenario main_write

:: 多选场景，指定报告输出目录
python ui-tests\run.py --exe target\release\floral-native.exe --scenario pad_pin --scenario reopen --out target\ui-tests\manual-1

:: 全部场景（每个场景独立工作区、独立进程）
python ui-tests\run.py --exe target\release\floral-native.exe --all --out target\ui-tests\all-1

:: 附加被测程序参数（例如 --silent）
python ui-tests\run.py --exe target\release\floral-native.exe --scenario pad_pin --args "--silent"
```

参数说明：

| 参数 | 说明 |
|---|---|
| `--exe PATH` | 被测 `floral-native.exe` 的显式路径（必填，不会自动猜测安装位置） |
| `--scenario ID` | 单选场景，可重复；`main_write` `pad_pin` `cross_window` `reopen` `open_external` `draft_conflict` `cycle_100` `resident_tiles` |
| `--all` | 依次运行全部场景 |
| `--out DIR` | 报告输出目录（默认 `target/ui-tests/<run_id>`） |
| `--src DIR` | 源码目录（默认 `floral-native/src`，实时扫描契约） |
| `--args "..."` | 附加给被测程序的命令行参数（空格分隔） |
| `--launch-timeout-ms N` | 等待窗口出现的超时（默认 15000） |
| `--keep-workspace` | 保留临时工作区（调试用） |

退出码：`0` 表示无 `fail`/`error`（`pass` 与 `blocked` 均返回 0）；有 `fail` 或 `error` 返回 `1`。

## 场景与真实源码接口对应

`harness/contract.py` 每次运行时从 `src/` 自动提取：

| 契约项 | 当前源码来源 |
|---|---|
| 宿主窗口类名 `FloralNativeHost` | `src/host.rs` `HOST_CLASS` |
| 主窗类名 `FloralNativeMainWindow` | `src/library.rs` `MAIN_CLASS` |
| `WM_TRAY_CALLBACK` / `WM_REQUEST_QUIT` | `src/host.rs` |
| `WM_CHANGED` / `WM_CONFIG_CHANGED` / `WM_QUERY_EXIT` / `WM_FORCE_DESTROY` | `src/shared.rs` |
| `WM_APP_PREVIEW_TASK` / `WM_APP_PREVIEW_SCROLL` | `src/preview.rs` |
| 热键 ID `HOTKEY_OPEN_NOTEPAD=1` / `HOTKEY_TOGGLE_VISIBILITY=2` | `src/host.rs` |
| 托盘命令 `CMD_SHOW_MAIN=1` / `CMD_QUICK_NOTE=2` | `src/host.rs` |
| 单实例互斥体与 `COPYDATA_MAGIC` | `src/host.rs` |
| CLI `--silent` 与启动文件扩展名 `.md/.markdown/.txt` | `src/main.rs` `src/host.rs` |
| 环境变量 `FLORAL_NOTEPAPER_CONFIG_DIR/DATA_DIR` | `src/storage/notes.rs` |

场景操作路径（全部定向消息，经 PID 校验）：

1. **main_write**：启动 → 找宿主窗口（`FloralNativeHost`）→ 等主窗（`FloralNativeMainWindow`）
   → 查主窗下 RichEdit/Edit 子控件 → `WM_SETTEXT` 写入中文多行 → `WM_GETTEXT` 回读 →
   500ms 时检查磁盘尚未出现 → 3s 内轮询 `metadata.json` 与正文文件逐字节核对。
2. **pad_pin**：`--silent` 静默启动 → 向宿主投递 `WM_HOTKEY(HOTKEY_OPEN_NOTEPAD)` →
   等便签窗口 → 检查置顶/工具窗样式 → `WM_CHAR` 逐字输入中文 → 等自动保存落盘 →
   定向点击图钉 → 验证深色 Markdown 磁贴没有可见子窗口 → 拖动正文 → 连续点击两行任务框，核对正文和落盘内容。
3. **cross_window**：静默启动 → 热键开便签 → 通过 `WM_COPYDATA`（单实例转发协议）与
   托盘回调唤起主窗 → 主窗修改同一条目并核对磁盘 → 记录第二窗口按 ID 打开同一条目的接口缺口。
4. **reopen**：静默启动 → 热键开便签 → 输入并等落盘 → `WM_CLOSE` + 退出流程 →
   同一隔离工作区重新启动 → 核对宿主窗口与磁盘笔记内容。
5. **open_external**：冷启动带 `.md` 路径 → 核对宿主/主窗与外部文件未被改写 →
   启动第二实例带 `.txt` 路径 → 核对第二实例转发后自行退出。
6. **draft_conflict**：静默启动 → 热键开便签 → 输入并落盘 → 程序外改写磁盘正文 →
   程序内继续输入并等待自动保存 → 核对磁盘未被覆盖、编辑控件仍保留草稿。
7. **cycle_100**：静默启动 → 记录基线句柄/GDI/USER/窗口数/内存 → 循环 100 次
   `WM_HOTKEY` 开便签 + `WM_CLOSE` 关闭 → 统计开/关时延 P95、句柄增量、GDI/USER 对象。
8. **resident_tiles**：静默启动 → 逐张「热键开便签 → 输入 → 等落盘 → 钉屏」→
   在 1/5/10/30 张可见磁贴时采样窗口数、句柄、GDI/USER 对象、私有工作集/私有提交/工作集与生成时延。

## 报告产物

每次运行写出到 `--out` 目录（默认 `target/ui-tests/<run_id>/`）：

- `report.json`：完整原始数据（身份核对、源码契约、每个场景的 checks/metrics/evidence/steps/cleanup）
- `report.md`：中文可读摘要
- `report.summary.json`：各场景状态与耗时

## 与 qa/ 的分工和复用

- `qa/qa_win.py`、`qa/samples.py`、`qa/runner.py` 负责原版对照、进程树内存/GPU 采样、
  合成样本库（empty/k1/k10/stress）与截图；本工具不重复实现这些能力。
- `harness/metrics.py` 在 `qa/qa_win.py` 存在时直接复用 `query_process` 的私有工作集等
  采样字段，在 `qa/samples.py` 存在时可直接调用 `build_library` 生成样本库；
  `qa/` 不存在或接口变化时退回 `win32.py` 内置采样，保证工具独立可用。

## 结果解读

- 主窗和快记使用 RichEdit 输入正文，工具栏、磁贴及预览由应用绘制。需要检查配色、遮挡和布局时，请查看实际窗口截图。
- 快记通过向宿主窗口投递 WM_HOTKEY 唤起。计时从消息投递到检测到窗口可见，轮询间隔为 50 ms，未计入首次输入文字的时间。
- 对于标记为 blocked 的场景，查看报告中的 evidence.interface_gap。退出码为 0 时仍可能存在未执行的场景。
