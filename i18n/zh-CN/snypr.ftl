# Snypr — 简体中文（zh-CN）

## 工具栏 — 工具按钮（提示）
toolbar-tool-select = 选择
toolbar-tool-rect = 矩形
toolbar-tool-ellipse = 椭圆
toolbar-tool-arrow = 箭头
toolbar-tool-line = 直线
toolbar-tool-highlight = 高亮
toolbar-tool-freehand = 画笔
toolbar-tool-number = 序号
toolbar-tool-text = 文字
toolbar-tool-blur = 模糊
toolbar-tool-redact = 涂抹遮挡
toolbar-tool-crop = 裁剪

## 工具栏 — 模式按钮（提示）
toolbar-mode-full = 全屏
toolbar-mode-screen = 屏幕
toolbar-mode-window = 窗口
toolbar-mode-region = 区域

## 工具栏 — 动作按钮 / 选择器
toolbar-annotate-tooltip = 标注（Shift+点击 或 Shift+回车）
toolbar-capture-tooltip-shift = 截图（回车）— 按住 Shift 进入标注
toolbar-capture-tooltip-plain = 截图（回车）
toolbar-color-tooltip = 工具颜色（含透明度）
toolbar-stroke-solid = 实线
toolbar-stroke-dashed = 虚线
toolbar-stroke-dotted = 点线
toolbar-font-size-tooltip = 字号（pt）
toolbar-undo-tooltip = 撤销（Ctrl+Z）
toolbar-clear-tooltip = 清除（Ctrl+L）
toolbar-cursor-tooltip = 截图中包含鼠标指针
toolbar-delay-tooltip = 截图前延时（秒）
toolbar-passthrough-tooltip = 切换指针穿透（P）
toolbar-save-tooltip = 保存（Ctrl+S 或回车）
toolbar-output-file = 目标：文件（Ctrl+O 切换）
toolbar-output-clipboard = 目标：剪贴板（Ctrl+O 切换）
toolbar-output-both = 目标：文件和剪贴板（Ctrl+O 切换）
toolbar-delay-label = { $secs } 秒
toolbar-font-size-label = { $pt }pt
toolbar-color-dialog-title = 选择颜色

## 选择器提示
selector-hint-region-empty = 拖动选择区域 — 回车/左键 确认，右键/Esc 取消
selector-hint-region-size = { $width } × { $height } — 回车/左键 确认，右键/Esc 取消
selector-hint-full = 所有显示器 — 回车/左键 确认，右键/Esc 取消
selector-hint-screen-selected = 当前激活的显示器 — 回车/左键 确认，右键/Esc 取消
selector-hint-screen-pick = 当前激活的显示器 — 回车/左键 确认，右键/Esc 取消
selector-hint-window-class-title = { $class }：{ $title } — 回车/左键 确认，右键/Esc 取消
selector-hint-window-class = { $class } — 回车/左键 确认，右键/Esc 取消
selector-hint-window-title = { $title } — 回车/左键 确认，右键/Esc 取消
selector-hint-window-selected = 已选中窗口 — 回车/左键 确认，右键/Esc 取消
selector-hint-window-pick = 点击一个窗口 — 回车/左键 确认，右键/Esc 取消

## 托盘菜单
tray-screenshot-full = 截图（全屏）
tray-annotate-region = 标注区域…
tray-draw-on-screen = 在屏幕上绘制
tray-quit = 退出

## 桌面通知
notify-copied = 截图已复制到剪贴板
notify-saved-single = 截图已保存
notify-saved-multi = 截图已保存
notify-saved-multi-body = { $first }（{ $count } 个文件）

## 用户可见的错误
error-edit-incompatible-per-output = `--edit` 不能和 `--per-output` 一起用（标注编辑器只处理一张图）
error-edit-requires-ui-feature = `--edit` 需要 `ui` 编译特性；请重新编译或去掉该参数
error-interactive-requires-ui-feature = 交互式选择器需要 `ui` 编译特性；请改用具体的 --region、--full 等参数
error-draw-requires-ui-feature = 这个 snypr 编译时没有 `ui` 特性，`draw` 不可用
error-invalid-region = 区域参数无效：{ $spec }（应为 X,Y,WxH）
error-invalid-region-size = 区域尺寸无效：{ $size }（应为 WxH）
error-overlay-no-monitor = 没有显示器落在请求的编辑区域里，没有可标注的内容
error-daemon-no-response = 守护进程关闭了连接但没有回应
error-daemon-message = 守护进程：{ $message }
error-no-display = 没有可用的 GDK 显示
error-no-monitors = GDK 没有报告任何显示器
error-gtk-exit = GTK 退出，状态码 { $code }
error-no-active-window = 当前没有获得焦点的窗口
error-no-focused-monitor = 当前没有获得焦点的显示器
error-no-focused-output = 当前没有激活的顶层窗口，或其输出未知
error-not-under-hyprland = 未设置 HYPRLAND_INSTANCE_SIGNATURE，snypr 似乎不在 Hyprland 下运行
error-not-under-sway = 未设置 SWAYSOCK，snypr 似乎不在 Sway 下运行
error-not-under-niri = 未设置 NIRI_SOCKET，snypr 似乎不在 Niri 下运行
error-unsupported-compositor = 当前合成器上没有检测到受支持的窗口管理器 IPC，此功能不可用
error-active-window-no-geometry = 找到了活动窗口，但该合成器的窗口管理器 IPC 不报告它的位置和尺寸，无法据此裁剪截图
error-no-draw-overlay = 当前没有在运行的绘制覆盖层
error-overlay-channel-closed = 绘制覆盖层已停止接受命令
error-editor-busy = 已有一个标注会话在进行中
error-malformed-request = 请求格式错误：{ $reason }
error-unknown-clipboard-kind = 未知的剪贴板类型 `{ $kind }`（应为 `regular`、`primary` 或 `both`）
error-unknown-sink = 未知的输出目标 `{ $sink }`（应为 `file` 或 `clipboard`）
