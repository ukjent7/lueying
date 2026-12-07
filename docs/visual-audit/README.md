# 掠影外观验收记录

本记录以 macOS 26–27 的原生完成度为设计参照。Apple 没有为这个 Windows 输入法提供产品验收或认证；这里的「通过」只指下表中的掠影验收项和对应样本，不表示 Apple 认可，也不表示整个项目符合 WCAG。

## 标准来源

| 代号 | 一手来源 | 采用的原则 |
| --- | --- | --- |
| A1 | [Apple HIG: Layout](https://developer.apple.com/design/human-interface-guidelines/layout)、[Toolbars](https://developer.apple.com/design/human-interface-guidelines/toolbars) | 用对齐、间距和分组传达信息层级；状态和命令能快速区分。 |
| A2 | [Apple HIG: Materials](https://developer.apple.com/design/human-interface-guidelines/materials)、[Color](https://developer.apple.com/design/human-interface-guidelines/color) | 克制使用玻璃与强调色；材质用于区分功能层，同时维持前景可读性。 |
| A3 | [Apple HIG: Accessibility](https://developer.apple.com/design/human-interface-guidelines/accessibility) | 检查浅色和深色的对比；不要仅靠颜色表达信息；尊重系统辅助功能。 |
| A4 | [Apple HIG: Motion](https://developer.apple.com/design/human-interface-guidelines/motion) | 动效需要有目的，可以减少，且不能成为唯一反馈。 |
| W1 | [WCAG 2.2 1.4.3: Contrast (Minimum)](https://www.w3.org/TR/WCAG22/#contrast-minimum) | 本项目把普通文字至少 4.5:1 作为量化参考。 |
| W2 | [WCAG 2.2 1.4.11: Non-text Contrast](https://www.w3.org/TR/WCAG22/#non-text-contrast) | 识别控件、状态所需的非文字视觉线索至少 3:1；不套用于装饰线。 |

上述网页于 2026-11-24 通过 Pi 的 Firecrawl 搜索和抓取核对；Apple HIG 是持续更新的指南，不是 macOS 版本认证清单。

## 2026-12-08 材质与可读性复核

后续质感变更按这三条验收：同尺寸并排截图能分辨高光、胎体和边缘；反光不能削弱符号、候选字和选中态，在明暗玻璃及高对比样本分别核对；Windows release 的黑瓷和玻璃都通过 130 / 200 MiB 探针。

- 工具栏黑瓷与候选窗共用 Rune 的填色、渐变和描边。暖月保留自身的径向渐变、月坑和真实挖空，工具栏撤掉了整条光照合成。明暗玻璃工具栏的固定场景截图与改前逐字节一致。
- 候选窗与设置预览共用实心选中底和同一圈描边。亮底上的展开箭头与滚动滑块沿用候选字已有的局部亮度采样。`glass-white` 样本中，箭头笔画附近的像素对比约从 1.3:1 提升到 6.4:1。这是固定截图中的局部读数。
- 设置窗撤掉浮动日月，搜索框使用 Rune Kit 的搜索图标和更清楚的提示文字。高对比模式下滚动到边缘的内容仍使用完整墨色。Windows 离屏键盘自检及候选窗展开、收起、换字、翻页的几何检查通过。
- 同一台 Windows 主机用 [release 内存探针](../../platforms/windows/win-e2e/MEMORY.md)交替测改前、改后。改后每种材质各两轮，空闲工作集与峰值分别取最大值，黑瓷为 124.0 / 193.0 MiB，玻璃为 123.5 / 194.0 MiB，均在 130 / 200 MiB 门槛内。每轮 24 次提交，测试仍使用原词典和 8M + 25M 双模型，候选摘要一致。
- 质感复核版用 Rune 原生的椭圆渐变表现黑瓷上沿到两侧的收光，给暖月加一处按钮范围内的反光。工具栏 75%、100%、150% 截图均保留文字与符号的辨识度。当前版 release 实测黑瓷 123.9 / 193.0 MiB，玻璃 123.5 / 193.0 MiB，候选摘要与上一版一致。

## 证据记录：2026-11-24

| 验收项 | 判据 | 结论及证据 |
| --- | --- | --- |
| L1 · 选择面板（A1） | 标题、列表、页脚各占独立区域；长文本截断，不覆盖计数；末行不裁切。 | **样本通过**：[浅色](evidence/picker-light.png)、[深色](evidence/picker-dark.png)、[系统配色](evidence/picker-contrast.png)。五行、长文本、五位数计数均出自真实 Rune 控件树。 |
| L2 · 工具栏（A1） | 状态、命令可分辨；三个缩放档不裁切、不碰撞，月相保留。 | **样本通过**：黑瓷 [75%](evidence/ceramic-075.png)、[100%](evidence/ceramic-100.png)、[150%](evidence/ceramic-150.png) 并排检查。只覆盖截图静止状态，不等同于 Windows 显示缩放、悬停和命中实测。 |
| L3 · 候选窗（A1、A2） | 横条和展开棋盘都能直接识别当前选中项；控制轨不遮盖候选文字；末行不裁切。 | **静态样本通过**：同一组候选的黑瓷 [横条](evidence/candidate-strip.png) / [棋盘](evidence/candidate-grid.png)。展开时仍选中「略影」，24 个可见候选独立于右侧控制轨。仅覆盖首屏、默认字号和单一选中位置。 |
| L4 · 字号与竖排（A1、A3） | 大字号竖排的九行均完整可见；长词用省略号截断；选中胶囊完整。 | **静态样本通过**：[候选窗](evidence/candidate-column-stress.png)及 [760 逻辑像素宽设置页](evidence/settings-candidate-stress.png)。[行距修复前](evidence/candidate-column-stress-before-spacing.png)取自外壳坐标已修正、但末行仍被裁掉的中间构建；新增布局测试覆盖三档倍率的竖排与棋盘。 |
| L5 · 设置导航与分组（A1） | 页头明确当前位置；相关控件成组；最小窗口的首屏中标题、搜索框、可见控件与页脚不互相遮挡。 | **静态首屏样本通过**：[输入](evidence/settings-nav-input.png)、[候选](evidence/settings-nav-candidate.png)、[扩展商店](evidence/settings-nav-extensions.png)、[词库](evidence/settings-nav-dictionary.png)、[关于](evidence/settings-nav-about.png)、[跨页搜索](evidence/settings-nav-search.png)。[候选改前](evidence/settings-nav-candidate-before.png)与[改后宽窗](evidence/settings-nav-candidate-wide.png)供对照。模型测试另查输入与候选页的可见选项未重复或遗漏。不涵盖滚动全程、键盘焦点、空搜索结果或原生显示缩放。 |
| L6 · 设置键盘路径（A3） | 能用键盘切分类、找到首屏外的选项并操作；焦点滚入可见区域；搜索框回车不会触发保存。 | **所测 Rune 路径通过**：[Windows 调试自检](evidence/settings-keyboard-selftest.txt)在 760×480 的离屏控件树中，从搜索切到候选页；Tab 到「下一词联想」时开关完整进入视口，空格确实切换；页脚支持 Tab、Shift+Tab 和聚焦时回车。保存仅验证派发到了真实回调，未写配置，也未实际关闭窗口。焦点环的像素对比、原生键盘事件和读屏仍待验。 |
| C1 · 选中文字（A3、W1） | 实心主题色上的普通文字不少于 4.5:1。 | **色值通过**：6 个预设各自浅/深值，12 个样本最低 **4.5479:1**；默认蓝 `#2f6fed` 与白字的组合是最低值。它不依赖玻璃背景。 |
| C2 · 实底选中轮廓（A3、W2） | 用于识别选中的填充与相邻实底至少 3:1。 | **色值通过**：6 个预设最低值分别为浅色选择面板 `#ffffff` 上 **4.5479:1**、深色选择面板 `#202127` 上 **3.5295:1**、深色预设配黑瓷 `#1b1c20` 上 **3.7433:1**。动态玻璃和扩展传入的任意主题色不在这组数据内。 |
| C3 · 选择面板元数据（A3、W1） | 数量、位置与快捷提示达到 4.5:1。 | **默认色值通过**：浅色 `#6a6e77` / `#ffffff` 为 **5.1100:1**，深色 `#8e929c` / `#202127` 为 **5.1533:1**。 |
| C4 · 系统辅助功能（A3） | 切换系统高对比、关闭透明度后，文字、状态和控件仍可辨。 | **部分有证据**：[选择面板](evidence/picker-contrast.png)、候选窗 [横条](evidence/candidate-strip-contrast.png) / [棋盘](evidence/candidate-grid-contrast.png) 走系统色分支。[修复前棋盘](evidence/candidate-grid-contrast-before.png) 的箭头和滚动滑块走低强调灰色；修复后均使用实色系统正文色，滚动滑块未被轨道底色盖住。普通黑瓷两张截图逐字节不变。未切换 Windows 系统高对比主题，也未测试其他系统配色、关闭透明度或实机命中。 |
| M1 · 活玻璃（A2、A3、W1、W2） | 明暗和高频背景中不露角，文字、命令图标和选中态始终可读；黑瓷和暖月辨识度保留。 | **部分有证据**：2026-11-29 的工具栏 合成暗底 / 合成亮底 静态样本中，捕获加 lens 之上没有整条 scrim，非选中静态字形只有局部描边，月亮沿真实弯月轮廓描边而不是垫黑整盘；黑瓷与玻璃兜底对照中，黑瓷保留暖月环境光而文字/命令笔画不被压暗，捕获不可用时的玻璃兜底是原生实底、不引入暖月发射体（样本用英文状态区分场景）。候选窗 [滚动条纹样本](evidence/candidate-glass-up-live.png) 中，收起时背板既铺满外壳，也继续更新。尚未验证原生桌面捕获、采集排除、系统合成、实时性能或各元素的动态对比。 |
| M2 · 动效（A4） | 展开/收起时，选中底色始终对应选中文字；旧控件不残留。减少动态效果时，面板不做空间形变。 | **部分有证据**：展开/收起时右端按钮与长轨连续变形，选中格提到胶囊上方，飞行中的邻居文字被胶囊裁掉而不是压在蓝底上；翻页时页级 stage 把内容与选中胶囊一起整页滑入/滑出，控制轨不随页移动；文字替换同帧落位。减动效样本中面板不做空间形变。已检查普通与减动效离屏样本，未验证实机交互或帧率。 |
| X1 · 一致性（A1–A3） | 候选条、展开棋盘、工具栏、选择面板和设置并排观察时属于同一产品，但不能抹掉中文状态字、暖月、玻璃与黑瓷的区别。 | **部分有证据**：设置页的高透、磨砂与黑瓷预览 与实际候选窗共用候选行、选中胶囊、箭头和材质绘制；真实桌面上的组合效果尚未验证。[原设置页](evidence/settings-nav-candidate-wide.png)是只复用几何、未渲染材质的历史样本。 |

色值来自 [`accents.rs`](../../platforms/windows/server/src/accents.rs) 和 [`theme.rs`](../../platforms/windows/server/src/theme.rs)。以 WCAG 的 sRGB 相对亮度计算 `(L亮 + 0.05) / (L暗 + 0.05)`，在比较阈值后才四舍五入。色值计算不是屏幕像素测量，不涵盖抗锯齿、悬停、合成或系统自定义配色。

## 模式徽标与圆角审计

| 表面 | 圆角检查 |
| --- | --- |
| 模式徽标 | 旧用法套了 Rune Kit 的标准小标签，角半径走 Kit 的 `xs`。卡片改用项目自己的徽标尺寸和半径，光标旁 46 × 32、半径 8 逻辑点，屏幕版各放大一倍。背景、边线与裁切沿用连续圆角。旧 Canvas 徽标只用于渲染基准，半径和字号与 Rune 共享。 |
| 候选窗与设置预览 | 共用候选表面半径。横条按短边一半取胶囊，棋盘与竖排以 20 逻辑点为上限。候选玻璃的背板外扩多少，采样框半径就增加多少，最终边界与交互外壳半径相同。候选右键菜单子行按外圆角减内边距计算。 |
| 浮动工具栏 | 条体、内容裁切和光学面使用同一胶囊半径。活玻璃的底层桌面采样单独铺满窗口矩形，圆角外仍有桌面像素。这条路径只能用真实 DWM 合成验证是否露角，静帧中的浅深合成背景不能代替实机验证。 |
| 选择面板 | 外壳与裁切统一用 16 逻辑点的连续圆角，选择与悬停行各用 6 逻辑点。两种行反馈占几何不同的区域，用键盘与鼠标分别触发。 |
| 设置窗 | 分组卡、弹窗和预览容器使用 12 逻辑点，导航行用 8。预览背景与内容一起裁切。设置窗框由窗口系统绘制，和窗内卡片分别核对。 |

模式切换时优先核对当前前台输入框里的组句锚点或 Win32 插入点。自绘输入框通过既有 UI Automation 工作线程读取活跃插入点，超时或失焦结果作废。没有可用插入点时，以前台窗口所在显示器的工作区为准，徽标中心在水平中线及自上而下三分之二处。卡片放大且背景更透，字保持实色。系统关闭透明或启用高对比时，使用实底。[Win32 插入点](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-guithreadinfo)、[坐标换算](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-clienttoscreen)。

Rune 让卡片沿中线收窄，立起来成为一条边时才换字，再展开另一面。连按切回原模式时，牌面沿当前宽度打开。系统或项目关闭动效时直接显示新面。[翻牌动图](evidence/mode-badge-flip.png)。

Windows 离屏逐帧轨迹中，光标旁和屏幕版的牌面分别从 46、92 逻辑点收至 1 点，中心偏移小于 0.1 点。2× 的浅、深和减少动态效果样本四个角像素均全透明。深色样本背景 alpha 从光标旁的 239 降到屏幕版的 193（满值为 255）。副屏负坐标、150% 缩放和候选窗避让通过几何单测，真实应用及双屏桌面上的定位仍需联测。

Windows 发行版带现有词典和 8M + 25M 模型实测。标准内存探针黑瓷空闲 124.00 MiB、峰值 192.99 MiB，玻璃空闲 123.53 MiB、峰值 193.91 MiB。用内存探针加 `--badge --rounds 2`，在候选棋盘展开时切换全半角，确认独立徽标窗口已经可见后采样。黑瓷空闲 123.95 MiB、峰值 192.99 MiB，玻璃空闲 123.83 MiB、峰值 193.61 MiB。

```powershell
foreach ($scene in 'caret', 'center', 'light', 'reduced') {
    $env:LYMOTIONTRACE = "badge-$scene.jsonl"
    Start-Process -Wait $exe -ArgumentList "--visual-badge $scene badge-$scene.png frames-badge-$scene"
}
Remove-Item Env:LYMOTIONTRACE
```

## 复现静态快照

以下命令在 Windows 调试构建使用实际 UI 绘制函数。它不启动常驻服务、不替换输入法，内容为固定样例，不采集用户剪贴板或桌面。`contrast` 强制走系统配色分支，不切换系统设置。工具栏百分比是应用内缩放；PNG 以 2× 设备倍率生成，玻璃用合成条纹供给生产光学和裁切路径。

```powershell
$env:LUEYING_NO_UIACCESS = "1"
cargo build --locked --target x86_64-pc-windows-gnu -p lueying-server -p lueying-settings
$exe = ".\target\x86_64-pc-windows-gnu\debug\lueying-server.exe"
& $exe --visual-picker light picker-light.png
& $exe --visual-picker dark picker-dark.png
& $exe --visual-picker contrast picker-contrast.png
& $exe --visual-toolbar ceramic 0.75 ceramic-075.png
& $exe --visual-toolbar ceramic 1 ceramic-100.png
& $exe --visual-toolbar ceramic 1.5 ceramic-150.png
& $exe --visual-toolbar glass-dark 1 glass-dark-100.png
& $exe --visual-toolbar glass-light 1 glass-light-100.png
& $exe --visual-toolbar glass-fallback 1 glass-fallback-100.png
& $exe --visual-candidate strip candidate-strip.png
& $exe --visual-candidate grid candidate-grid.png
& $exe --visual-candidate column-stress candidate-column-stress.png
$settings = ".\target\x86_64-pc-windows-gnu\debug\lueying-settings.exe"
& $settings --visual-settings-candidate default settings-candidate.png
& $settings --visual-settings-candidate stress settings-candidate-stress.png
foreach ($material in 'clear','frosted','ceramic','solid','contrast') {
    & $settings --visual-settings-candidate $material "settings-preview-$material.png"
}
foreach ($scene in 'input','candidate','extensions','dictionary','about','search') {
    & $settings --visual-settings-page $scene "settings-nav-$scene.png"
}
& $settings --visual-settings-candidate default settings-nav-candidate-wide.png
& $exe --visual-candidate strip-contrast candidate-strip-contrast.png
& $exe --visual-candidate grid-contrast candidate-grid-contrast.png
```

候选窗快照走生产控件树，但固定在静止态，不接入生产事件循环；修复前的棋盘留作历史对照，当前构建不复现旧图。

### 设置页材质预览

三种材质对照 从上到下是同一示例背景上的最高透玻璃、最大磨砂、当时的黑瓷。每行均裁自设置页的原始 1× 快照，背景不取自桌面。第三行保留作旧光照参考；当前预览与候选窗共用下节的石墨釉面，不再从胶囊投射蓝光。

`--visual-settings-candidate sequence <帧目录>` 在**同一个**离屏设置窗口内将磨砂草稿由 0 改到 1，再回到 0，不写配置。在 960×680 样本中，高透与磨砂改变了候选横条范围内的 16,831 个像素，预览区内其余像素不变；调回 0 后，整个预览区与初始图逐像素一致。另查了关闭动态效果时的实底和窄窗大字号竖排九行。这是渲染验证，不是安装版、实机拖动或帧率测试。

## 复现设置键盘路径

沿用上节的 Windows 调试构建，在 PowerShell 中运行：

```powershell
$report = Join-Path $env:TEMP "lueying-settings-keyboard-selftest.txt"
Start-Process -FilePath $settings -ArgumentList "--selftest", ('"{0}"' -f $report) -Wait
Get-Content -Encoding UTF8 $report
```

报告应包含 `结果:通过`；`键盘:` 各行列出实际焦点路径及滚动量。自检不打开设置窗口，不写用户配置，也不会通知常驻服务重读。

## 复现候选窗动效对照

以 60 fps 虚拟时钟渲染，0.25 秒请求展开，1.00 秒请求收起。帧带从左到右、从上到下读取，每三帧保存一张（间隔 50 ms，34 张）。使用黑瓷、固定大小窗口、向下展开；走生产控件树和 Rune 动画，调试驱动模拟形态切换，未经过 TSF 或系统窗口合成。

本节下列 2026-11-24 帧带是历史对照：`*-before` 记录更早的「移动但错位」行为，其余帧带记录格子在形态切换提交里瞬移到终态、只有外壳过渡的方案。

- **历史普通动效**：[修复前](evidence/candidate-motion-normal-before.png)第 18 帧可见胶囊先换位置、文字还在滑，第 60 帧选中文字落在胶囊外；[历史即时落地](evidence/candidate-motion-normal.png)文字与胶囊同帧对齐，只让外壳改变高度。展开途中，尚未展开到的行仍会被外壳裁切。
- **历史减少动态效果**：[修复前](evidence/candidate-motion-reduced-before.png)第 60 帧还能看到滑块残段；[历史即时落地](evidence/candidate-motion-reduced.png)收起帧只剩横条控件。采样帧中没有中间高度。

```powershell
New-Item -ItemType Directory -Path motion-normal,motion-reduced
& $exe --visual-candidate-motion normal candidate-motion-normal.png motion-normal
& $exe --visual-candidate-motion reduced candidate-motion-reduced.png motion-reduced
```

### 黑瓷换字与切换选中项

同一候选、同一主题色的静态对照：上为之前的点光源与全窗光照，下为当前石墨釉面。选中胶囊不再向周围投光；只换候选字的帧也直接绘制，不拆出两张浮点背景和文字纹理。工具栏的暖月不在这条渲染路径里。

- `typing`：固定选中第 2 项，将第 2 项自身换成宽度不同的词（含单字/双字）七次。126 帧中没有开启选中动画；选中胶囊宽度直接变到新字宽，没有追弹簧；42 张输出图包含七种不同的第 2 项。
- `flight` / `flight-page`：同页移动、移动中改向时，始终为同一个可见胶囊，没有重新挂载。翻页时旧页/新页各自带着自己的选中胶囊，由页级 stage 整页滑入/滑出，控制轨留在原地；`flight-reduced` 的胶囊只出现在目标槽。常规同页滑动场景留出弹簧收尾时间后，210 帧 Rune 动效审计无告警。
- 这些是 Windows 离屏调试场景，不是从真实按键到屏幕的延迟测量。

```powershell
$env:LYFRAMES = '210'
foreach ($scene in 'typing','flight','flight-page','flight-reduced') {
    $env:LYMOTIONTRACE = "$scene.jsonl"
    Start-Process -Wait $exe -ArgumentList "--visual-candidate-motion $scene $scene.png frames-$scene"
}
Remove-Item Env:LYMOTIONTRACE, Env:LYFRAMES
python docs/visual-audit/check-candidate-selection.py typing.jsonl flight-page.jsonl
# $rune 指向所用版本的 Rune 源码目录。
python "$rune/scripts/motion-audit/analyze.py" --script docs/visual-audit/candidate-selection-scenario.json --fail flight.jsonl
```

### 箭头变滚动条、选中胶囊伸缩

展开和收起动图 为 1× 向下展开的合成玻璃样本，保留每三帧一张的原始图像；在支持 APNG 的浏览器中可循环播放。板内不足一屏时没有滚动条，右端仍是按钮。

60 Hz 的 126 帧轨迹里，右端控件的高度从 22 点长到 200 点，再缩回 22 点。选中「略映」时，胶囊宽度从 70 点拉到 112 点后停在 108 点；收起时缩到 66 点再回到 70 点。全程胶囊中心与所选格子中心之差不超过 0.02 点，两个箭头笔画各自的转轴没有挪位。减动效样本的 34 张图里，胶囊只有横条和棋盘两种终态矩形。

```powershell
New-Item -ItemType Directory -Force morph-frames | Out-Null
$env:LYMOTIONTRACE = 'morph.jsonl'
$env:LYFRAMES = '126'
& $exe --visual-candidate-motion glass-down morph.png morph-frames
Remove-Item Env:LYMOTIONTRACE, Env:LYFRAMES
python docs/visual-audit/check-candidate-morph.py morph.jsonl
```

[几何回归检查](check-candidate-morph.py) 会检查节点未重挂载、轨道双向连续、胶囊双向弹性与落点对齐。另有 [Rune motion-audit 场景](candidate-morph-scenario.json)，用其 `analyze.py --script` 可检查同一份轨迹。两次形变都没有 `snap` 或 `expect-missing`；整窗通用审计并非全绿，仍报告切换时序号与棋盘格卸载、不可见图层仍在采样，以及一次离屏慢帧。这些样本不能证明真实桌面的交互或性能。

### 中途反向与滑块跟手

同一虚拟时间表依次展开、途中收起、收起途中再展开，最后回到横条。向下和向上摆位各采 210 帧。外壳和控制轨两次都从中间高度接着走，固定边最大漂移 0.02 点，胶囊中心与选中格中心最大偏差 0.02 点。箭头和滚动轨的点击区也跟着画面走。减少动态效果时，外壳和控制轨直接切到终点。

Rune 的命中测试会在向上展开和回收中定位正在移动的箭头，确认该位置能命中展开按钮。测试也确认收起时，箭头还在同一帧绘制的面板内，但已经超出终点矩形。Windows 回落输入直接使用 Rune 发布的绘制矩形转发鼠标。指针测试覆盖一行内前后拖动、松手回到行位置、回落中重新抓住滑块。拖动中的位置在下一次绘制跟住指针，重新按住时使用已呈现的位置。真实桌面的鼠标到屏幕延迟未测。

Windows 发行构建带现有词典和 8M + 25M 模型运行内存探针。黑瓷空闲 124.00 MiB、峰值 192.99 MiB，玻璃空闲 123.90 MiB、峰值 193.97 MiB。两个样本都低于 130 / 200 MiB，均完成 24 次上屏，候选序列校验值相同。

```powershell
$env:LYFRAMES = '210'
foreach ($scene in 'reverse', 'reverse-up', 'reverse-reduced') {
    $env:LYMOTIONTRACE = "$scene.jsonl"
    Start-Process -Wait $exe -ArgumentList "--visual-candidate-motion $scene $scene.png frames-$scene"
}
Remove-Item Env:LYMOTIONTRACE, Env:LYFRAMES
python docs/visual-audit/check-candidate-morph.py --reverse reverse.jsonl reverse-up.jsonl reverse-reduced.jsonl
```

### 向上展开与玻璃背板

用同一虚拟时间表，把生产光学处理的输入换为按桌面坐标生成的三色明暗条纹，面板贴固定窗口底边向上展开。对照收起的第 60 帧：[修复前](evidence/candidate-glass-collapse-before.png)外壳仍接近棋盘高度，背板却已换成横条大小；[首次修复后](evidence/candidate-glass-collapse.png)外壳内的条纹保持连续，但背板像素会短暂停在旧画面。

历史玻璃捕获中，普通动效同窗收起时保留的是原棋盘**采样范围**（450 ms），不是旧像素；仍按原有节奏更新，随后恢复为横条采样。合成条纹在虚拟时间滚动，[完整帧带](evidence/candidate-glass-up-live.png)和第 [60 帧](evidence/candidate-glass-live-0060.png) / [66 帧](evidence/candidate-glass-live-0066.png)显示收起期间纹理继续变化。两帧中 `(x=240, y=166)` 的 PNG RGB 从 `(88, 43, 28)` 变为 `(68, 36, 25)`；同坐标静止条纹对照仅从 `(56, 31, 21)` 变为 `(58, 33, 22)`（外壳压光也随尺寸变化）。两帧在 `x=240` 的最后一个非透明像素都在 `y=209`，即该样本的窗口底边；这不是 TSF 光标位置测量。原有静止条纹普通及减动态帧带均逐字节不变。这些证据验证离屏渲染，不替代 Windows 实机录屏。

```powershell
New-Item -ItemType Directory -Path glass-up,glass-up-reduced,glass-up-live
& $exe --visual-candidate-motion glass-up candidate-glass-up.png glass-up
& $exe --visual-candidate-motion glass-up-reduced candidate-glass-up-reduced.png glass-up-reduced
& $exe --visual-candidate-motion glass-up-live candidate-glass-up-live.png glass-up-live
```

### 候选条的灰角和底边

修复前后对照：左列是修复前，右列是修复后。上行的候选条向上展开，叠在浅底上；下行向下展开，叠在深底上。两版均以透明窗口输出同一组 RGBA 样本，未改变折射用的合成条纹。旧动效帧使用不透明黑色清屏，不能证明面板外的透明度。

在 1× 的 480×210 窗口中，静止横条高 40 像素。修复前，向上样本在条上方有 24 行非透明像素，向下样本在条下方有 28 行；两个样本的四个角点 alpha 均为 255。修复后，上下两种摆位的外部空白区非透明像素数均为 **0**，四个角点的 alpha 也均为 **0**。这是 Windows 离屏渲染的结果，不含真实桌面捕获或 DWM 合成。

在仓库根目录用调试构建复测。脚本从独立的黑瓷参考帧读取动画中的实际高度，检查展开、收起途中的轮廓外 alpha（弧边允许 1 像素抗锯齿），同时检查横条下缘仍有玻璃折射，没有露出未经处理的采样图。

```powershell
New-Item -ItemType Directory -Force edge-ref,edge-up,edge-down | Out-Null
& $exe --visual-candidate-motion normal edge-ref.png edge-ref
& $exe --visual-candidate-motion glass-up edge-up.png edge-up
& $exe --visual-candidate-motion glass-down edge-down.png edge-down
.\docs\visual-audit\check-candidate-edges.ps1 -Reference edge-ref -Up edge-up -Down edge-down
```

### 最高透明度下的候选字

候选条对照：左列修复前，右列修复后；上行是白底，下行是左白右暗底。两版都使用最高透明度（磨砂为 0）。分区样本的采样外环全部是暗色；可以区分按文字下方的面板区域换色和按外环换色。白底条的玻璃透明度通道、选中词区域与修复前一致；纯暗底条的 RGBA 输出逐像素不变。

在 1× 的白底离屏样本中，未选中词「掠影」的笔画与玻璃背景对比度从 **1.49:1** 提升到 **9.93:1**，序号「1」从 **1.16:1** 提升到 **6.48:1**。测法：在暗底参考图中分别找最接近正文色或序号色的五个笔画像素，固定坐标，在两张白底图上与同一行的无字背景（`x=70`）按 sRGB 相对亮度计算对比度，取中位数。这是特定字形与背景的实测，不是对所有抗锯齿边缘或任意壁纸的保证。

```powershell
& $exe --visual-candidate glass-white white.png
& $exe --visual-candidate glass-dark dark.png
& $exe --visual-candidate glass-split split.png
& $exe --visual-candidate glass-grid-white grid.png
```
