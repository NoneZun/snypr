# 个人修改版说明

本仓库是 [noirbizarre/snypr](https://github.com/noirbizarre/snypr) 的个人二创版本，
基于上游 `main` 分支（提交 `6508309`）修改。原项目作者为 noirbizarre，遵循上游
许可证（见 `LICENSE`）。所有功劳归原作者，这里只有个人使用习惯上的改动。

## 改动内容

- **中文界面**：新增 `i18n/zh-CN/snypr.ftl`，工具栏提示、选择器提示、通知和报错全部中文。
- **滚轮切换模式**：截图界面里鼠标在屏幕任意位置滚动，可在全屏 / 屏幕 / 窗口 / 区域之间切换。
- **单击即截图**：除区域模式外，单击一下直接完成截图；区域模式下快速单击（300ms 内且未拖动）确认，按住超过 300ms 松手不截。
- **窗口模式高亮**：鼠标下的窗口不再被遮罩盖住，四周压暗，亮区跟随鼠标移动。
- **冻结画面**：呼出截图界面时先抓取一帧，之后整个选择阶段（切换模式、窗口高亮、
  框选、倒计时）都以这张冻结帧为背景，视频和动画不再在背后继续动。抓帧有 300ms
  上限，超时或个别显示器抓取失败时自动降级，不会拖慢界面。
  - `SNYPR_FREEZE=0`（也接受 `false` / `no` / `off`）退回实时背景。
  - `SNYPR_FREEZE_TIMEOUT_MS=500` 可调整抓帧上限（默认 300ms）。
  - 部分显示器没有冻结帧时，那块屏幕画不透明深色底，而不是让实时画面透出来。
- **提示文字下移**：操作提示移到屏幕下方，避免挡视线。
- **窗口列表只认屏幕上看得见的工作区**：窗口模式的高亮和截图目标只包含当前正在显示的
  工作区上的窗口。冻结帧覆盖所有输出，每块屏显示的是它自己的 active workspace，所以
  「当前」指每块输出各自在显示的那个 workspace（niri 侧取 `Workspaces` 里所有
  `is_active` 的 workspace）；别的 workspace 上的窗口即使坐标和某块屏重合，也不会被
  选中——冻结帧里根本没有它们，拿它们去高亮/裁切只会对不上。判断不出来（列表为空、没有
  任何 active、查询失败）时退回未过滤的旧行为，不会把窗口列表清空。
- **取消行为**：区域模式有选区时，右键 / Esc 先清除选区重新框，没有选区才退出截图；其他模式下右键 / Esc 直接退出。

## 构建与安装

```bash
cargo build --release
install -Dm755 target/release/snypr ~/.local/bin/snypr
```

然后把 niri 的截图快捷键指向 `~/.local/bin/snypr`：

```kdl
Mod+Shift+S hotkey-overlay-title="截图" { spawn "/home/你的用户名/.local/bin/snypr" "screenshot"; }
```

## 同步上游

```bash
git remote add upstream https://github.com/noirbizarre/snypr
git fetch upstream
git merge upstream/main
```
