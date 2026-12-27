# EmailAutocomplete

EmailAutocomplete 是一个面向 Windows 10/11 的离线邮箱地址自动补全桌面工具，使用 Tauri 2、Rust 和原生 HTML/CSS/JavaScript 构建。用户在普通输入控件中输入半角 `@` 后，程序读取当前邮箱输入上下文，并在不抢占键盘焦点的悬浮气泡中显示常用邮箱后缀。

## v0.4.0 功能

- 使用 Windows 全局低级键盘钩子识别半角 `@`，忽略全角 `＠`。
- 使用 UI Automation 读取当前焦点输入控件；保留微信键盘缓存降级框架和诊断能力。
- 内置国内、海外常用邮箱后缀，按常用度、输入前缀和内存采纳次数排序。
- 透明、无边框、置顶、不激活的候选气泡，支持鼠标滚轮循环切换。
- 支持全局 `Tab` 和鼠标左键点击候选补全。
- 只追加缺失的邮箱后缀，不覆盖或删除输入框中已有的文字。
- 写入优先使用剪贴板粘贴，失败时回退到 Unicode 逐字符输入；失败会在气泡中提示。
- 默认在当前目标显示器右上角显示，可在设置页切换为跟随输入框或鼠标附近。
- 使用目标显示器的 `rcMonitor` 物理像素矩形钳制气泡位置，全屏时自动回退到右上角安全位置。
- 提供系统托盘、开机自启、定位设置持久化和退出时卸载键盘钩子。
- 隐藏窗口使用 WebView2 Low 内存级别，延时后将渲染进程挂起。

## 运行环境

- Windows 10 或 Windows 11，64 位。
- Microsoft Edge WebView2 Runtime。
- 日常运行不需要联网，不使用 AI 模型，也不会上传输入内容。
- NSIS 安装包使用 WebView2 在线引导程序；仅当系统尚未安装 WebView2 Runtime 且选择由安装器下载时，安装过程才需要网络。
- 普通使用不需要管理员权限。
- Windows UIPI 不允许普通权限进程与管理员权限窗口交互。如果目标程序以管理员身份运行，本工具也需要以相同权限运行。

## 从源码构建

构建依赖：

- Rust stable
- Tauri 2 CLI
- MSYS2 MinGW-w64 工具链，且 `gcc.exe`、`windres.exe` 和链接工具位于 `PATH` 中
- 也可以使用配置完整的 MSVC 工具链

不要把 MinGW、MSYS2、Cargo 或 Windows 用户目录的绝对路径写进源码或配置文件。构建工具应通过正常 `PATH` 查找。

安装 Tauri CLI：

```powershell
cargo install tauri-cli --version "^2"
```

开发运行：

```powershell
cd src-tauri
cargo tauri dev
```

执行检查：

```powershell
cd src-tauri
cargo check
cargo test --lib
```

前端为静态 HTML/CSS/JavaScript，没有 Node.js 构建步骤。可在项目根目录执行：

```powershell
node --check src/bubble.js
node --check src/main.js
```

构建 NSIS 安装包：

```powershell
cd src-tauri
cargo tauri build --bundles nsis
```

默认产物位置：

```text
src-tauri/target/release/email-autocomplete.exe
src-tauri/target/release/bundle/nsis/EmailAutocomplete_<version>_x64-setup.exe
```

窗口、托盘、EXE 和安装程序图标使用同一套蓝色 `@` 图标。修改 `src-tauri/icons/tray-icon.png` 后，可从项目根目录重新生成：

```powershell
cargo tauri icon src-tauri/icons/tray-icon.png
```

## 使用流程

1. 启动 EmailAutocomplete，程序默认在系统托盘运行，`main` 和 `bubble` 窗口初始均隐藏。
2. 在记事本、浏览器等目标应用的输入框中输入半角 `@`，继续输入邮箱前缀和已输入域名，例如 `zhang@g`。
3. 候选气泡出现在当前显示器右上角，或者出现在设置页选择的输入框/鼠标附近。
4. 使用鼠标滚轮循环切换候选，按 `Tab` 或左键点击候选项完成补全。
5. 程序只追加缺失后缀。例如 `hello zhang@g` 采纳 `@gmail.com` 后变为 `hello zhang@gmail.com`。
6. 右键系统托盘图标可打开“设置”、切换“开机自启”或退出程序。
7. 在设置页选择定位模式并点击“保存设置”，修改立即生效并在重启后保持。

## 设置

设置页提供两种定位模式：

- “屏幕右上角显示（默认）”：显示在当前目标显示器右上角，距屏幕边缘 16 个物理像素。
- “跟随输入框/鼠标附近显示”：优先显示在 UIA 输入框右下角；UIA 矩形不可用时跟随鼠标。所有坐标最终都会钳制到当前显示器的安全区域。

本地配置保存在 Tauri `app_config_dir()` 下的 `settings.json`。在 Windows 上对应：

```text
%APPDATA%\com.emailautocomplete.app\settings.json
```

该文件属于用户本地运行数据，不应提交到 Git。文件不存在或无法解析时，程序使用代码中的默认值 `top_right`。仓库不需要提供真实 `settings.json`；如后续需要说明配置格式，应使用不含个人信息的示例文件。

## 诊断日志

诊断日志默认关闭。可通过以下任一方式启用：

- 启动程序时添加 `--diagnostics`。
- 设置环境变量 `EMAIL_AUTOCOMPLETE_DIAGNOSTICS=1`。
- 运行期间调用 `set_diagnostics_enabled(true)` Tauri command。

日志写入：

```text
%LOCALAPPDATA%\EmailAutocomplete\logs\diagnostics.log
```

诊断模式可能记录前台窗口类名、进程名、UIA 返回文本、候选内容和写入策略，其中可能包含用户输入片段。提交问题前请先检查并清理日志。`*.log`、诊断标记文件和本地运行目录均已加入 `.gitignore`。

## 隐私说明

- 邮箱匹配和写入逻辑在本机执行，不依赖远程服务。
- 当前采纳计数只保存在内存中，重启后不会保留。
- 程序不包含遥测或自动上传逻辑。
- 定位设置保存在本机 `%APPDATA%` 目录。
- 诊断日志默认关闭，开启后也只写入本机。
- 本地设置、日志、数据库、WebView2 用户数据和构建产物均不应提交到 Git。

## 已知问题

### 微信 PC 端聊天输入框

当前版本在微信 PC 端聊天输入框内仍无法稳定打开候选气泡，也无法完成自动补全。这是 v0.4.0 已知的主要兼容问题。

可能原因包括：

- 微信 PC 4.x 聊天输入框属于自绘/Qt/MMUI 控件，不向 UI Automation 暴露可靠的文本、焦点或边界。
- 微信处理按键及输入法合成的方式与普通 Win32 输入框不同，低级键盘钩子和模拟输入可能无法获得完整上下文。
- 微信以管理员身份运行时会受到 Windows UIPI 隔离。

后续计划是增加针对微信版本和输入框实现的独立适配层，并验证输入法合成、光标位置和粘贴路径；在完成真实版本矩阵测试前，不把微信聊天输入框列为可用场景。

除上述微信兼容问题外，当前版本在已验证的记事本和普通输入框场景中未发现其他影响主要使用的已知问题。第三方应用仍可能因 UIA 支持、输入法、焦点策略或 `Tab` 拦截方式不同而存在差异。

### 其他运行限制

- 仅支持 Windows。
- 精简系统需要安装 WebView2 Runtime。
- 目标程序以管理员身份运行时，本工具需要相同权限。
- 当 Tauri 自身的 WebView 窗口拥有键盘焦点时，低级键盘钩子可能无法收到部分按键。
- 部分游戏、Qt 或自绘控件不提供 UIA 文本和控件矩形，此时只能使用鼠标定位或键盘缓存等降级路径。

## 截图

截图位待补充。建议发布时添加以下真实截图：

- 在记事本中输入 `hello zhang@g` 并显示候选气泡。
- 使用鼠标滚轮切换高亮候选。
- 鼠标左键或 `Tab` 补全后保留原文字的对比。
- 系统托盘菜单。
- v0.4.0 设置页和两种定位模式。

截图前必须裁掉或遮盖电脑名、真实用户名、用户目录、窗口路径和其他环境信息。例如，以 `LAPTOP-` 开头的电脑名、真实用户名和 `%USERPROFILE%` 路径都不要出现在截图中。请使用虚构邮箱和演示文本，不要包含真实邮箱、手机号、微信账号、聊天内容、学号或姓名。

## 项目结构

```text
src/                        气泡与设置窗口的静态前端
src-tauri/src/              钩子、UIA、设置、候选排序、窗口与托盘逻辑
src-tauri/capabilities/     Tauri 窗口权限
src-tauri/icons/            应用、窗口、托盘及打包图标
src-tauri/tauri.conf.json   Tauri 窗口与打包配置
src-tauri/Cargo.toml        Rust 依赖与 release 配置
```

用户的 `settings.json` 只存在于应用配置目录，不进入本仓库。

## 版本记录

### 0.4.0

- 修复其他应用全屏时气泡可能出现在屏幕外的问题。
- 定位统一使用目标显示器 `rcMonitor` 物理像素边界，并保留至少 8px 安全边距。
- 默认定位改为当前显示器右上角，支持跟随输入框/鼠标模式。
- 跟随模式遇到全屏窗口时自动回退到右上角安全位置。
- 设置页支持定位模式切换和 `settings.json` 持久化。
- 设置修改立即生效，移除设置窗口 2 秒自动关闭逻辑。

### 0.3.0

- 统一安装包、可执行文件、窗口和托盘图标。
- 增加鼠标左键点击候选补全。
- 修复填充覆盖已有文本的问题，改为只追加缺失后缀。
- 隐藏窗口使用 WebView2 Low 和挂起策略降低后台内存。

### 0.2.x

- 增加分阶段诊断日志和可开关诊断入口。
- 建立微信自绘输入框键盘缓存降级框架。
- 增加托盘、开机自启和设置占位窗口。
- 优化后台 WebView2 内存占用。

### 0.1.0

- 创建 Tauri 2 的 `main` 与透明 `bubble` 窗口。
- 增加全局 `@` 钩子、UIA 上下文读取和邮箱正则匹配。
- 增加内置邮箱后缀表、候选排序和候选气泡。
- 增加滚轮切换与 `Tab` 采纳的基础流程。

## 开发说明

项目在需求分析、实现、测试和文档整理过程中使用了 AI 编码助手辅助。提交者仍应对代码、依赖、隐私、安全性和许可证承担责任；如课程或组织政策要求披露 AI 辅助情况，请保留本节说明。

## 许可证

本项目使用 [MIT License](LICENSE)。
