# Sylvakru 播放页歌词展示规格（可照抄实现版）

> 分析对象：开源 Flutter 播放器 **sylvakru v4.6.1**（`pubspec.yaml` 中 `version: 4.6.1+14`，`lib/base/app.dart:3` 常量 `versionNumber = '4.6.1'`）。
> 源码解压位置（临时，仅供核对）：`D:\文档\Trae-CN\temp_20261113_01\_sylvakru_src\sylvakru-main`。
> 目的：把它的歌词页体验移植到 **Rust + Slint 1.18** 的 Yotium 上。本文所有数值、曲线、阈值均取自源码，标注了文件与行号。
> 本文只描述 sylvakru 的行为与可移植结论，不涉及 Yotium 源码改动。

---

## 0. 结论速览（先看这 12 条）

| # | 结论 | 依据 |
|---|---|---|
| 1 | 歌词是**单列纵向列表**，没有黑胶/封面与歌词并排叠加；封面与歌词是左右两栏（横屏）或上下堆叠（竖屏） | `landscape_view/pages/landscape_lyrics_page.dart:113-203`、`portrait_view/pages/portrait_lyrics_page.dart:403-433` |
| 2 | 当前行的**行顶部**对齐到视口高度的 **25%（展开页）/ 40%（折叠页）**，不是“整行居中” | `lyric_list_view.dart:149-151`、`158-162` |
| 3 | 通过列表**首尾占位项**（首 25%/40%、尾 65%/45%）让第一行和最后一行也能到达锚点 | `lyric_list_view.dart:415-433` |
| 4 | 当前行字号 = `16 + 用户偏移 + 展开加成(桌面 +8 / 移动 +16) + 桌面自适应偏移`；其余行同字号、**同一颜色 50% 透明度** | `lyric_list_view.dart:472-482`、`512-522`、`571-575` |
| 5 | 当前行放大 1.05、其余 0.95，**300ms** 隐式动画 | `lyric_list_view.dart:544-547` |
| 6 | 没有描边、没有阴影、没有每行粒子；页面内唯一的“渐变”是竖屏视口上下边缘的**淡出遮罩**（顶部 10%、底部 20%） | `portrait_lyrics_page.dart:356-373` |
| 7 | 自动跟随不是 `animateTo` 固定时长，而是**临界阻尼弹簧**（ω=11，settle ≈ 0.42s），逐帧积分 | `lyric_list_view.dart:126-134`、`274-322` |
| 8 | 在弹簧之上叠了“行级波浪”：每行按“距首可见行的行数 × 40ms”延迟采样位移，像 Apple Music 那样一行行落下 | `lyric_list_view.dart:34-95`、`596-607` |
| 9 | 手动滚动后 **2000ms** 解除“手滚锁定”，但**不会立刻跳回**——要等**下一次换行**才动画回中 | `lyric_list_view.dart:400-413`、`153-194` |
| 10 | 单击任意行 = `seek(line.start + 1ms)`；无长按、无右键、**无悬停浮层**（只有 InkWell 默认 hover 高亮 + 手型光标） | `lyric_list_view.dart:483-494` |
| 11 | 逐字高亮只在**当前行且整首歌词是逐字格式**时启用；实现是“同一 token 叠两层文本 + ShaderMask 硬切”，不是字符级补间 | `lyric_list_view.dart:551-564`、`702-762` |
| 12 | 逐字进度用**墙钟自增的本地时钟**（`displayPosition`），不是播放器 position 流；seek 时用 `updateLyricsNotifier` 重建 | `lyric_list_view.dart:633-687`、`audio_handler.dart:909-916` |

---

## 1. 歌词页整体结构

### 1.1 宿主分支

入口是 `LyricsPageLayer`，宽度不足走竖屏，否则横屏；路由转场 500ms：

- `lib/layer/lyrics_page_layer.dart:37-43`：`isTooNarrow(context)` → `PortraitLyricsPage`，否则 `LandscapeLyricsPage`。
- `lib/base/utils/dynamic_lyrics_page_route.dart:8-49`：500ms；竖屏从底部 `SlideTransition`，横屏 `FadeTransition`，曲线 `Curves.easeInOutCubic`。

同一个 `LyricsListView` 还会被 4 处复用，只是 `expanded` 不同：

| 宿主 | 位置 | expanded | 视口尺寸 | 锚点 |
|---|---|---|---|---|
| 竖屏·控制页 | `portrait_lyrics_page.dart:429-433` | false | 剩余高度（封面 + 标题 + 工具条 + 进度条 + 控制条之外） | 40% |
| 竖屏·展开歌词页（PageView 第 2 页） | `portrait_lyrics_page.dart:848-859` | true | 整页高度 − 50px 底部留白 | 25% |
| 横屏/桌面（窗口足够高） | `landscape_lyrics_page.dart:180-186`（`expanded: pageHight < 600 ? false : true`） | true（H≥600） | 右栏 `pageWidth × 0.45` 宽，贯穿上下 | 25% |
| 迷你窗底部 | `mini_view/mini_view.dart:107-123` | false | 窗口剩余高度 | 40% |

### 1.2 竖屏结构（自上而下）

`portrait_lyrics_page.dart:191-341` 的 `Column`：

1. 顶部安全区 +15px（`:195`）。
2. **标题区**（二选一，`:196-321`）：
   - 常规：居中标题 20px/粗体，副标题 14px（艺人 - 专辑），各 36px / 28px 高，超宽自动跑马灯（`text_scroll`）。
   - 矮屏（`screenHeight - 400 < screenWidth * 0.85`，`:69`）：改为 **左侧 80px 封面 + 右侧标题** 的横向排列（`:196-256`）。
3. 10px 间隔（`:322`）。
4. `Expanded` 内是 `PageView`（`:324-339`）：第 1 页是“大封面 + 歌词 + 工具条 + 进度条 + 控制条”，第 2 页是“铺满的展开歌词”。
5. 控制页里：
   - 大封面 `mobileWidth * 0.84` 宽，圆角 `mobileWidth * 0.04`，`elevation: 15`（`:405-424`）；
   - 30px 间距；
   - 歌词视口 `Expanded`，左右内边距 40px（矮屏 0）（`:429-433`）；
   - 工具条：收藏 / 定时 / 剩余时间 / 字号 ± / 更多（`:435-472`）；
   - 进度条 `SeekBar`（左右 30px）（`:473-481`）；
   - 播放控制条（`:483`、`:819-846`）；
   - 底部 40px 留白（`:485`）。

> 关键点：**封面在歌词上方**，歌词视口是 `Expanded`，所以“当前行 40%”是相对这块剩余区域，不是相对整屏。

### 1.3 横屏/桌面结构

`landscape_lyrics_page.dart:74-203`，一行两栏：

- 左栏（`Spacer` + `Column`，`:115-155`）：
  - 封面尺寸 `min(pageWidth * 0.3, pageHight * 0.6)`（移动端 0.35/0.7）（`:78-81`）；
  - 封面圆角 `size * 0.05`，`elevation: 15`（`:137-145`）；
  - 高窗口（≥600）时，封面下方还有标题/艺人/专辑与播放控制（`:148-151`）；
  - 左栏整体垂直居中（上下 `Spacer`）。
- 中间间距 `pageWidth * 0.05`（`:156`）。
- 右栏固定 `pageWidth * 0.45` 宽（`:157-200`）：
  - 桌面顶部 75px 留白（`:161`）；
  - 矮窗口（<600）时标题信息移到歌词上方（`:163-171`）；
  - `Expanded` 内是歌词列表（`:173-188`），无边缘淡出；
  - 矮窗口时播放控制放在歌词下方（`:190-197`）。

### 1.4 视口裁剪与边缘淡出

- 裁剪：`ScrollablePositionedList`（`lyric_list_view.dart:414-442`）自身按视口裁剪；父级 `Expanded` 决定视口高度。
- 淡出只存在于**竖屏**，包在 `lyricWidget` 外层（`portrait_lyrics_page.dart:356-373`）：
  - `ShaderMask` + `BlendMode.dstIn`；
  - 线性渐变 `[transparent, grey50, grey50, transparent]`，stops `[0.0, 0.1, 0.8, 1.0]`；
  - 即：**顶部 10% 淡出、底部 20% 淡出**，中间 70% 完全不透明。
- 横屏/桌面/迷你窗**没有**这个遮罩，属于硬裁剪。

### 1.5 首尾占位与可滚范围

`lyric_list_view.dart:414-433`：

- `itemCount = lines.length + 2`；
- `index 0` = 顶部 spacer，高 `parentHeight * 0.25`（expanded）或 `0.4`；
- `index lines.length + 1` = 底部 spacer，高 `parentHeight * 0.65` 或 `0.45`；
- 歌词行索引 `i` 实际对应 item `i + 1`。

底部 spacer 故意比 `1 - anchor` 小（0.65 vs 0.75、0.45 vs 0.6），这样最后一行仍能被推到锚点上方，而不是被列表末端夹住。

### 1.6 行高与行间距

没有显式行高/行距，行高 = 文本自然高度 + 上下 padding：

| 形态 | 上下 padding | 字号 | 估算行高 |
|---|---|---|---|
| 折叠（`expanded=false`） | 5px（`lyric_list_view.dart:498`） | 16 + 用户偏移 | ≈ 29px（16 × 1.2 + 10） |
| 展开（桌面） | `15 + (pageH - 700) × 0.025`（`:472-477`） | 16 + 8 + 用户偏移 + 自适应 | 1280×800 ≈ 71px；1920×1080 ≈ 104px |
| 展开（移动） | 15px | 16 + 16 = 32 | ≈ 68px |

无 `line-height` 覆盖，按字体 ascent+descent（约 1.15–1.2 倍字号）计算。翻译行会再加一行（见 §3.4），行高随之增加。

---

## 2. 行的视觉层级

核心实现：`lyric_list_view.dart:454-609`（`LyricLineWidget`）。

### 2.1 参数表

| 属性 | 当前行（`isCurrent`） | 已播放行（`i < current`） | 未播放行（`i > current`） |
|---|---|---|---|
| 字号 | 基础字号（见 §2.2） | **与当前行完全相同** | **与当前行完全相同** |
| 字重 | `lyricsFontWeightNotifier`，默认 `w700` | 同左 | 同左 |
| 颜色 | `lyricsPageForegroundColor` **100%**（逐字行则用 accent 色） | 同色 **α=128（50%）** | 同色 **α=128（50%）** |
| 缩放 | **1.05** | 0.95 | 0.95 |
| 透明度 | 1.0 | 0.5 | 0.5 |
| 描边/阴影 | 无 | 无 | 无 |

要点：

1. **已播放行和未播放行在视觉上完全一样**，源码里没有第三档颜色。层级只靠“当前 / 非当前”两档 + 1.05/0.95 缩放。
2. 颜色不是写死的白/灰，而是从封面主色生成的对比色（见 §2.3），所以换封面会整体变色。
3. 非当前行不是“变暗色”，而是**同一颜色的 50% alpha**（`textColor.withAlpha(128)`，`:571-575`），叠在模糊封面背景上。

### 2.2 字号公式

`lyric_list_view.dart:472-518`：

```text
fontSize = 16
         + lyricsFontSizeOffset            // 用户设置，步进 2
         + (expanded ? (isMobile ? 16 : 8) : 0)
         + fontSizeOffset                  // 仅桌面

// 桌面自适应（isMobile == false）
paddingHeight  = 15 + (pageH - 700) * 0.025
fontSizeOffset = clamp(min((pageH - 700) * 0.075,
                           (pageW - 1050) * 0.025), 0, +∞)
```

实测例子（用户偏移 0）：

| 窗口/设备 | expanded | 字号 | 上下 padding |
|---|---|---|---|
| 390×844 手机折叠 | false | 16 | 5 |
| 390×844 手机展开 | true | 32 | 15 |
| 1280×800 桌面 | true | 29.75 | 17.5 |
| 1920×1080 桌面 | true | 45.75 | 24.5 |
| 2560×1440 桌面 | true | 61.75 | 33.5 |

> 移植提醒：桌面这套“窗口越大字越大”的无上限公式，是 sylvakru 的观感核心之一；如果 Slint 端做固定 19px，会明显不对味。

### 2.3 颜色来源

- 当前行/非当前行基色：`lyricsPageForegroundColor`（`base/services/color_manager.dart:152-159`）。
  - vivid（封面取色）主题：`contrastColorTheme.regular`；
  - light：`grey.shade900`；dark：`grey.shade300`。
- 逐字当前行高亮色：`lyricsPageHighlightTextColor`（`:161-168`）：
  - vivid：`contrastColorTheme.accent`；
  - light：黑；dark：`grey.shade200`。
- `contrastColorTheme` 由封面主色生成（`base/utils/contrast_color_generator.dart:13-41`）：
  - `regular`：色相 +180°，饱和度 0.10，亮度 0.90（深底）/ 0.15（浅底）——保证可读；
  - `accent`：色相 +20°，饱和度 `(s+0.3).clamp(0.4, 0.6)`，亮度 0.95/0.15。
  - 每次切歌在 `audio_handler.dart:674-681` 重新生成并刷新歌词页颜色。
- 背景：封面铺满 + `BackdropFilter(blur 30)` + 封面主色 `α=180` 的蒙层（竖屏 `portrait_lyrics_page.dart:174-190`；横屏 blur 为 `pageW*0.03/pageH*0.03`，`landscape_lyrics_page.dart:88-106`）。非 vivid 主题则纯色背景。

### 2.4 对齐

`lyric_list_view.dart:526-547`：

- 默认居中（折叠）；**展开模式强制左对齐**（`textAlign: left`，`CrossAxisAlignment.start`）。
- 对唱（TTML `ttm:agent`）：声部 1 左、声部 2 右，展开/折叠都生效。
- 缩放锚点跟随对齐：左对齐 `centerLeft`、右对齐 `centerRight`、居中 `center`。
- 文案 padding：展开 `EdgeInsets.fromLTRB(25, paddingHeight, 30, paddingHeight)`；折叠 `symmetric(vertical: 5, horizontal: 15)`（`:495-498`）。

### 2.5 翻译行

- 每行可带多条翻译（`LyricLine.translates`，`services/lyric.dart:47`）。
- 渲染在当前行文本下方，同一 `Column`（`lyric_list_view.dart:577-586`）。
- 字号 = 主字号 − 8（展开）/ − 4（折叠）；**始终 50% alpha**；字重与主行一致；对齐继承主行。
- 翻译行也**不参与逐字高亮**。

### 2.6 缩放动画

`AnimatedScale(scale: isCurrent ? 1.05 : 0.95, duration: 300ms)`（`:544-547`），隐式动画、默认 `Curves.linear`。缩放锚点随对齐变化（`:537-542`）。

> 注意：没有过渡的“颜色动画”，颜色是瞬间切换的（`setState` 重建）；只有缩放是动画的。

---

## 3. 滚动行为

### 3.1 触发源

`lyric_list_view.dart:348-354`：监听 `currentLyricsIndexNotifier` → `scroll2CurrentIndex()`。

`currentLyricsIndexNotifier` 的写入点在 `base/audio_handler.dart:221-284`：播放器 position 流每来一帧就重算（高频），但只有“索引真的变了”才通知（`:271-279`）；另外维护一个“同时活跃行集合” `lyricsActiveIndicesNotifier`，只在集合变化（换行边界）时更新（`:240-243`），供行级高亮/对唱使用，避免每帧重建所有行。

### 3.2 四条滚动路径（按优先级）

`lyric_list_view.dart:153-194`：

```text
scroll2CurrentIndex():
  i = currentLyricsIndex
  if userDragging || loadingSong || i >= lines.length: 只把 jump 置 false，return
  if list 未 attach: jump = false; return

  if jump:                              # 首次 / 切歌 / 前后台恢复 / 尺寸变化
      endWave()
      jumpTo(index = i+1, alignment = anchor)      # 瞬移，无动画
  else if i < 0:                        # 还没到第一行
      endWave()
      scrollTo(index 0, 600ms, easeInOutCubic)     # 一次性回顶
  else if item(i+1) 已在布局窗口内:      # 近距换行
      startGlide(i+1)                  # 弹簧 + 波浪
  else:                                 # 远距（例如 seek 跨半首歌）
      endWave()
      scrollTo(index i+1, 600ms, easeInOutCubic, alignment=anchor)  # 包内交叉淡入
  jump = false
```

- `jump` 初始为 `true`；任何一次调用后变 `false`，直到：App 从后台恢复（`:371-377`）、`LyricsListView` 自身重建的 post-frame（`:389-395`）、以及上面列出的特殊路径。
- “是否已布局”用 `itemPositionsListener` 里是否存在该 item 判断（`:175-177`），不是按时间差判断。

### 3.3 弹簧参数（近距自动跟随）

`lyric_list_view.dart:126-134`、`:196-346`：

| 参数 | 值 | 含义 |
|---|---|---|
| `_glideOmega` (ω) | **11.0** | 临界阻尼；约 `4.6 / 11 ≈ 0.42s` 稳定 |
| 稳定判据 | 误差 < 1px 且速度 < 10px/s | 停止推流，进入波浪排空 |
| `dt` 上限 | 0.032s | 防止掉帧导致过冲 |
| 每帧位移 | `-velocity * dt` | 通过 `scrollOffsetController.animateScroll` 发出 |
| 每帧动画时长 | `dt * 0.9` | 比帧间隔略短，保证每帧位移在下一帧前落地（120Hz 不抖） |
| 曲线 | `Curves.linear` | 每帧只走一小段，曲线无意义 |
| 卡死判定 | 误差变化 < 0.5px 且速度 > 50px/s 连续 5 帧 | 承认“到达边界夹住”，放弃弹簧 |

积分公式（源码 `:284-288`）：

```text
accel   = -ω² · error - 2ω · velocity   // error 单位 px，正 = 目标行在锚点下方
velocity += accel · dt
traveled += velocity · dt
emitScrollDelta(-velocity · dt)
```

其中 `error = (target.itemLeadingEdge - anchor) * viewportHeight`（`:262-264`），即**用已布局项的真实前缘位置**反馈，而不是假设固定行高。

> 这条非常关键：sylvakru **不做行高假设**，全部用 `ScrollablePositionedList` 提供的 `itemLeadingEdge`（0~1 的视口比例）闭环。移植到 Slint 时若自己算 `index * 行高`，遇到多行歌词/翻译行会累积误差。

### 3.4 行级波浪（Apple Music 式级联）

实现在 `LyricGlideWave`（`lyric_list_view.dart:34-95`）与行包装（`:596-607`）：

- 弹簧只负责“整块刚性位移”；每行再额外叠一个 `Transform.translate(y = lagFor(itemIndex))`。
- `lagFor`：
  - 以**首个可见行**为基准，`delayMs = (itemIndex - firstVisibleIndex) * 40`，夹在 `[0, 600]`；
  - 在“累计位移时间序列”里取 `now - delayMs` 时刻的位移，`lag = delayed - current`；
  - 最上面的行延迟 0（跟随最紧），越往下延迟越大，视觉上像波浪一样依次落下；
  - 每行 lag 是“时间 + 行号”的纯函数，无每行状态，行中途进入视口也天然一致；
  - 弹簧停稳后，lag 会自然衰减到 0，最长排空 `700ms`（`_waveDrainMs`，`:134`、`:337-345`）。
- 采样缓冲最多 110 帧（`:37`）；重定向（连续换行）时**不清空**缓冲，保证速度连续、不跳变（`:43-50`）。
- 可在设置里关闭（`lyricWaveEnabledNotifier`，`:19`；设置项 `base/widgets/settings_list.dart:617-634`），关闭后整块刚体移动。

### 3.5 手动滚动与恢复

`lyric_list_view.dart:400-413`（`NotificationListener<UserScrollNotification>`）：

- 滚轮/拖动产生非 idle 通知 → `userDragging = true`，取消恢复计时器；
- 回到 idle → 启动 **2000ms** 计时器，到点把 `userDragging = false`；
- `userDragging` 期间：`scroll2CurrentIndex` 直接 return（但 `jump` 被置 false）；`_glideTick` 也立刻 `_endWave()` 停止推流；
- **恢复后不会立刻回中**：2s 只是重新允许自动跟随，真正回中发生在**下一次换行**（`currentLyricsIndexNotifier` 变化），且走弹簧动画，不是 jump；
- 如果用户停在长间奏/最后一行，可能长时间不回中——这是源码的真实行为，不是 bug 漏写。

### 3.6 快速连续滚动

- 新目标到来时 `_startGlide` 不清零 `_glideVelocity`（只在 `_endWave` 里清零），所以**保留动量**、换向时自然过渡（`lyric_list_view.dart:196-211`）；
- 波浪缓冲保留，行不会“跳一下再走”；
- 若目标行在两次换行间已滚出已布局窗口，转交 `scrollTo` 600ms 交叉淡入（`:246-260`），并标记 `_waveHandedOff` 防止重复触发。

### 3.7 生命周期/尺寸变化

- 窗口尺寸变化：`LayoutBuilder` 的 `postFrameCallback` 每次都把 `jump = true` 并强制回中（`:386-395`），所以 resize 是**瞬移**，不走弹簧。
- App 后台 → 前台：`jump = true` 并立即回中，然后重新挂监听（`:370-384`）。
- 切歌：`loadingSong = true` 期间所有推流停止（`:229-234`），列表用 `ValueKey(currentSong)` 重建（`portrait_lyrics_page.dart:383-388`），新列表从 `jump = true` 开始。

---

## 4. 交互

| 交互 | 行为 | 依据 |
|---|---|---|
| 单击行 | `audioHandler.seek(line.start + 1ms)`（+1ms 避免落到上一行末尾） | `lyric_list_view.dart:485-490` |
| 双击 | 无特殊处理（两次单击 = 两次 seek） | 无代码 |
| 长按 | **无** | 无手势注册 |
| 悬停 | 仅 `InkWell` 默认 hover 高亮 + `SystemMouseCursors.click`；**没有浮层、没有时间戳、没有预览** | `:483-494` |
| 悬停形状 | `SmoothRectangleBorder(smoothness: 1, radius: 10)` 的圆角水波纹 | `:491-494` |
| 滚轮/触摸拖动 | 列表原生滚动（`ClampingScrollPhysics`） | `:415` |
| 进度条拖动 | 拖动中歌词不动，松手才 seek | `base/widgets/seekbar.dart:144-187` |
| 桌面沉浸 | 页面 5s 无鼠标移动 → 隐藏光标与顶栏控件，鼠标一动恢复 | `landscape_lyrics_page.dart:41-72`、`:243-255` |
| 竖屏下滑关闭 | 拖动超过屏高 1/3 或速度 > 500 → pop；否则 250ms `easeOutCubic` 回弹 | `portrait_lyrics_page.dart:74-128` |

> 与用户直觉的差异：sylvakru **没有**“悬停显示完整歌词/时间”的浮层，也**没有**长按复制/分享。它只有“点一下跳转”。

---

## 5. 逐字/逐词高亮

### 5.1 何时启用

- 解析结果 `ParsedLyrics.isKaraoke == true`（任一行有 >1 个带时间 token 时为真，`services/lyric.dart:428-430`、`715-717`）；
- 且该行是当前活跃行（`lyricsActiveIndicesNotifier.value.contains(index)`）；
- 只有**当前行**渲染 `KaraokeText`；其余行即使有 token 也渲染普通 `Text`（`lyric_list_view.dart:551-576`）。

### 5.2 Token 模型

`services/lyric.dart:12-36`：

```dart
class LyricToken {
  final Duration start;
  final String text;
  Duration? end;      // 解析后一定补齐
}
```

- 行文本 = 所有 token 文本拼接（`textBuffer`，`:409-422`）。
- token 的 `end` 推断规则（`:411-421`、`707-714`）：
  1. 显式 `end` 属性；
  2. 下一个 token 的 `start`；
  3. 最后一个 token 用段落 `end`；
  4. 仍为空 → 用歌曲总时长（`:441-443`、`:734-736`）。

### 5.3 渲染方式（不是逐字符补间）

`lyric_list_view.dart:702-762`，每个 token 是一个 `WidgetSpan`，内部 `Stack`：

1. 底层 `Text(token.text, color: transparent)`：只用来占位/定宽（桌面歌词场景会给阴影）；
2. 上层 `ShaderMask(blendMode: srcIn, child: Text(token.text, style: 高亮色))`；
3. `shaderCallback` 用 `LinearGradient(colors: [c, c.withAlpha(128)], stops: [p, p])`。

效果：

- `p = 0` 整个 token 是 **50% 透明度**；`p = 1` 整个 token 是**满不透明高亮色**；
- `stops` 两个值相等 → **硬切边界**，没有柔和渐变；
- 进度是**按 token 整体线性推进**，不是按字符：只有当 token 本身就是单字（逐字 LRC）时，才呈现“一个字一个字亮”；
- 一个 token 内不会出现“半个字亮”的柔和过渡。

### 5.4 进度计算

`lyric_list_view.dart:702-719`：

```text
position = displayPosition + currentSong.lyricsTimeOffset
p = position <= token.start ? 0
  : position >= token.end ? 1
  : (position - token.start) / (token.end - token.start)
```

### 5.5 本地时钟（关键设计）

`lyric_list_view.dart:633-687`：

- `displayPosition` 初值 = `audioHandler.getPosition()`（构建那一刻）；
- 播放中用 `Ticker`（每帧）把 `displayPosition += now - lastSyncTime`，即**墙钟自增**；
- 暂停 → `ticker.stop()`；恢复 → 重新同步 `lastSyncTime` 再启动（`:642-653`）；
- seek 后：`audio_handler.dart:909-916` 里的 `updateLyricsNotifier.value++` 触发重建，且外层给了 `UniqueKey()`（`:556`），强制新 State 用新的 position 初始化；
- 目的：播放器 position 流频率低（几十~几百 ms），逐字会一顿一顿；墙钟自增可获得逐帧平滑，seek/暂停时再校准。

> 移植时如果直接用播放位置驱动逐字，会看到明显的“步进感”；必须做“位置 + 墙钟外推 + seek 时重置”。

### 5.6 与行级高亮的关系

- 行级“是否当前”用**区间集合**判定（`services/lyric.dart:581-591`）：

```text
active = { i | position >= line[i].start
             && (line[i].end == null || position < line[i].end) }
```

- 这是为了对唱：两行时间窗重叠时**同时点亮**（`audio_handler.dart:240-243`）；
- 但 `currentLyricsIndexNotifier` 仍是单值，用于滚动锚定。

---

## 6. 时间轴与数据规则

### 6.1 LRC 解析

`services/lyric.dart:345-446`：

| 规则 | 实现 |
|---|---|
| 行时间正则 | `^[\[<](\d{2}):(\d{2})[.:](\d{1,3})[\]>]`（`:358`），同时接受 `[`/`<`、`.`/`:` |
| 词时间正则 | `[\[<](\d{2}):(\d{2})[.:](\d{1,3})[\]>]([^\[<]*)`（`:359`） |
| 小数位 | 1~3 位，右补 0 到 3 位（`:101-106`） |
| 空行 | 先剔除（`:352`） |
| 排序 | 按时间稳定排序；同一时间点：**有词时间的行在前**（原唱），普通行在后（翻译），再按原顺序（`:365-391`） |
| 翻译判定 | 与上一行 `start` 完全相同（`:399-400`），且不是逐词行 → 文本进 `lastLyric.translates`（`:431-433`），不新增行 |
| 逐字判定 | 一行内 >1 个非空 token → `isKaraoke = true`（`:428-430`） |
| 空 token 行 | 单个空白 token 的行直接丢弃（`:424-427`） |
| 兜底 | 全空 → “无歌词”占位；解析不出 → “解析失败”占位（`:353-356`、`:438-440`） |

### 6.2 行结束时间（决定“亮多久”）

`services/lyric.dart:548-574`：

```text
end = 显式 end ?? 最后一个 token 的 end
若存在“下一行 start > 本行 start”：
    end = max(end, nextStart)     # 本行一直亮到下一行开始
若 end 缺失或 <= start：
    end = nextStart ?? 歌曲时长
    （若仍 <= start 则置 null = 一直亮）
最后一行：end 保持 null 或 = 歌曲时长
```

- 也就是说：**行的高亮窗口默认延到下一行开始**，即使逐字 token 已经结束（唱完后整行仍亮着，直到下一句）。
- 重叠时（对唱）：若下一行开始时间**早于**本行自己的 end，则保留本行自己的 end，不提前截断；若下一行开始**晚于**本行 end，才延长到下一行开始（`:562-564`）。

### 6.3 TTML（可选实现）

`services/lyric.dart:110-123`（识别）、`:602-739`（解析）：

- 以 `<tt` 开头（跳过 BOM/`<?xml?>`）即视为 TTML；
- 每个 `<p>` = 一行；`begin` 缺省时取第一个 token 的 `start`；
- 带 `begin` 的 `<span>` = 词 token；嵌套 span 会被拍平到最内层带时间的叶子；
- 同一 `begin` 的段落：标了 `x-translation`，或既无 `agent` 又无逐词 → 视为翻译；否则视为对唱第二声部；
- `ttm:agent`：两个及以上 person 声部时，按出现顺序左右交替（`:498-539`）；多人/合唱/独唱居中；
- `tts:textAlign` / `itunes:alignment` 优先覆盖声部推断；
- `ttm:role="x-bg"` 标记背景和声（渲染层目前未做特殊样式，只存字段）。

### 6.4 时间偏移

- 每首歌一个 `lyricsTimeOffset`（毫秒，可正负），存库（`base/data/database.dart:40`）；
- 应用位置：`position + offset`（`audio_handler.dart:232`、`lyric_list_view.dart:708-711`）；
- 调整入口：歌词页“调整歌词”面板，±100ms（`portrait_lyrics_page.dart:682-738`）。

### 6.5 索引计算

`audio_handler.dart:248-279`：

- 快速路径：若旧索引 `i` 仍满足 `lines[i].start <= pos <= lines[i+1].start` 且活跃集合未变 → 直接返回，避免每帧全表扫描；
- 正式计算：`pos >= lines.last.start` → 最后一行；否则取“最后一个 `start <= pos` 的行”；
- 索引变化才通知 UI；活跃集合变化也会触发（`indexChanged || widgetActiveChanged`）。

---

## 7. 与播放控制的关系

| 事件 | 歌词响应 | 依据 |
|---|---|---|
| **暂停** | 索引不变、列表不动；逐字 ticker 停止（进度冻结在暂停瞬间）；弹簧/波浪停止 | `lyric_list_view.dart:642-653`、`:229-234` |
| **恢复播放** | 逐字 ticker 重新以 `DateTime.now()` 同步后启动；位置流继续驱动索引 | `:642-653` |
| **切歌（上一首/下一首/自动下一首）** | `loadingSong = true` → 推流全停；重新解析歌词 + 重算主题色；`currentLyricsIndex = -1`、活跃集合清空；列表按新歌 `ValueKey` 重建，`jump = true`；首次索引到达时**瞬移**到该行 | `audio_handler.dart:674-681`、`:784-792`、`portrait_lyrics_page.dart:383-388` |
| **点歌词行 seek** | `seek(start + 1ms)`；位置流回溯/前进后索引变化 → 近距弹簧 / 远距 600ms 交叉淡入 | `lyric_list_view.dart:485-490`、`:173-190` |
| **拖动进度条** | 拖动过程歌词**不动**（`dragValue` 只改滑块）；松手 `seek` 后索引跳变，按“远距/近距”规则滚动 | `seekbar.dart:144-187` |
| **调整歌词偏移 ±100ms** | 下一帧位置流到达后索引可能改变 → 正常跟随；逐字进度立即用新 offset | `audio_handler.dart:232`、`lyric_list_view.dart:708` |
| **单曲循环** | `load()` 重走切歌流程（索引 -1 → 瞬移回第一行） | `audio_handler.dart:184-190` |
| **播放到结尾** | 最后一行 `end = null`/歌曲时长，保持高亮 | `services/lyric.dart:548-574` |
| **App 后台→前台** | 强制 `jump` 回中，并恢复监听 | `lyric_list_view.dart:370-384` |

---

## 8. 照抄实现的顺序（最小可行 → 完整）

**P0 数据层**

1. 解析：行时间、词时间、翻译行、行 `end` 推断、`isKaraoke`；
2. 维护 `currentIndex` + `activeSet` 两套状态，索引只在变化时通知；
3. 每首歌 `timeOffset`。

**P1 视图层**

1. 行列表 + 首尾 spacer（锚点 25%/40%）；
2. 当前行/非当前行两档样式（满色 vs 50%，1.05/0.95 缩放）；
3. 字号公式（含桌面自适应）；
4. 单击 seek(+1ms)。

**P2 滚动**

1. `jump` 路径（首帧/切歌/resize/回前台）；
2. 弹簧（ω=11、dt 上限 32ms、每帧位移）；
3. 远距 600ms `easeInOutCubic` 兜底；
4. 手滚 2s 解锁；
5. 可选：行级波浪。

**P3 逐字**

1. 当前行 token 化渲染；
2. 本地墙钟 `displayPosition`；
3. seek 重置；
4. 硬切 wipe 或按字符拆 token。

---

## 9. 在 Slint 中实现时需要注意的点

> 目标工程：`F:\creat it\Ycho Music\Yotium`，Slint 1.18、`compat-1-2`、`renderer-femtovg`（`Cargo.toml`）。现有播放页歌词见 `ui/app.slint:3175-3298`，状态与跟随在 `src/main.rs:5490-5528`。

### 9.1 富文本 / 逐字动画：Slint 没有

- Slint 的 `Text` 只有单一样式（一个 font-size / weight / color），**没有 `TextSpan`**，也没有 `ShaderMask`、文字渐变、文字描边。
- 三种落地方式，按还原度排序：
  1. **双 Text + 裁剪（推荐）**：底层 Text 用 50% alpha 作“未唱”，上层 Text 用满色作“已唱”，上层放在一个 `clip: true` 的 `Rectangle` 里，矩形宽度 = `progress × 文本宽度`。这就是 sylvakru `ShaderMask` 的等价物（它也是硬切，没有柔和边）。
  2. **按 token 横向排布**：`HorizontalLayout` + 每个 token 一个上述“双 Text 裁剪”组件，逐个 token 给宽度和进度。能还原“逐词/逐字”粒度，但见 9.2/9.3 的代价。
  3. **退化为整行变色**：只按行切换颜色，不做 wipe。Yotium 现状就是这一档（`ui/app.slint:3215-3229`）。
- Slint 没有“文字阴影”之外的效果；sylvakru 桌面版给 token 加了黑色阴影，页面版没有，可以忽略。

### 9.2 文本测量：Slint 不给你“这句话有多宽”

- Slint 没有公开的 measure API，`Text` 的隐式尺寸只在布局系统内部使用；要把 `progress` 映射成裁剪宽度，必须知道 token/行的像素宽度。
- 可行做法：
  - Rust 侧用 `ab_glyph` / `fontdue` / `cosmic-text` 按当前字体、字号、字重预先测量，把 `width` 作为模型字段传给 Slint；
  - 换字号（用户 ±2、窗口 resize、桌面自适应）时必须重算；
  - 中文字体 fallback 会影响宽度，测量用的字体必须与 Slint 实际渲染字体一致（显式设置 `font-family`）。
- 更省事的折中：**只在单行文本上做裁剪 wipe**，宽度直接绑定 `Text` 的 `width`（如果该行 `wrap: no-wrap` 且父宽已知），逐词粒度则放弃。

### 9.3 滚动容器：没有 `scrollTo(index, alignment)`

- sylvakru 依赖 `ScrollablePositionedList` 的 `jumpTo/scrollTo(index, alignment)` 和 `itemLeadingEdge` 反馈。Slint 的 `Flickable`/`ScrollView` 只有 `viewport-y`，**没有按索引定位**，也**没有“某项已布局”的回调**。
- 必须自己做：
  - 行高数组（固定行高最简单；有翻译行/换行时高度会变）；
  - `contentY = lineTop[i] - anchor × viewportHeight`；
  - 首尾 padding：`topPad = anchor × H`，`bottomPad = (1 - anchor) × H`（Yotium 现有实现用 `Math.max/min` 夹取，见 `ui/app.slint:3188-3199`，但它锚点固定在垂直居中）。
- Slint 默认的 `ScrollView` 会带滚动条与惯性；想要 sylvakru 的“无滚动条 + 自控位移”，用 `Flickable` + 自绘更稳，或在 `ScrollView` 里关掉滚动条（视版本属性支持情况）。

### 9.4 弹簧与行级波浪：`animate` 不够用

- Slint 的 `animate <prop> { duration; easing; }` 是“从当前值到目标值”的补间，**没有弹簧物理**，也没有临界阻尼曲线；中断时虽然会从当前值重启动画，但速度不连续，快速连切时会“顿一下再走”。
- 要还原 ω=11 的临界阻尼，最稳的是 **Rust 侧 16ms 定时器**：
  - 维护 `error/velocity/traveled`，每帧积分并 `set_viewport_y(...)`；
  - 不要每帧重建 model，只改标量属性（`slint::Timer` + 属性 setter）；
  - 用 `request_redraw` 由属性变更自动触发。
- 行级波浪更麻烦：需要“按行号延迟采样历史位移”。Slint 端拿不到历史值，只能在 Rust 侧保存环形缓冲（对应 `LyricGlideWave._samples`，`lyric_list_view.dart:39-59`），再把每行的 `lag` 写回模型。每帧更新所有行的模型开销大，建议：
  - 只更新可见行（用 `viewport-y` + 行高自己算可见区间）；
  - 或者第一版先不做波浪，只做刚体弹簧——观感差距主要在“级联感”，不在跟随精度。
- Yotium 现状是 `animate lyric-offset { 220ms; ease-out; }`（`ui/app.slint:2348`），属于“固定补间”，与 sylvakru 的物理弹簧不是一回事；换成弹簧后 `lyric-offset` 的角色要改成“手动偏移”而不是“全部位移”。

### 9.5 手滚检测：没有 `UserScrollNotification`

- Slint 不提供“用户正在滚动”的通知；`Flickable` 的 `viewport-y` 变化无法区分“用户拖的”还是“代码设的”。
- 做法：
  - 在 Rust 侧设一个 `self_scrolling` 栅栏：代码写 `viewport-y` 时置位，下一帧清掉；
  - 用户通过 `scroll-event` / `TouchArea.moved` 触发时，清空栅栏并开始 2s 计时；
  - 或者像 Yotium 现在这样：歌词区不用 Flickable，自己接 `scroll-event` + `lyric-offset`（`ui/app.slint:3244-3258`），手滚状态完全由回调驱动（`src/main.rs:2197-2200`、`5508-5528`）。这条路更可控，但**没有触摸拖动惯性**。
- sylvakru 的 2s 只是“解除锁定”，不是“2s 后回中”；Yotium 现在是“5s 后自动恢复跟随”，两者语义不同，移植时不要混淆。

### 9.6 边缘淡出：没有 mask

- Slint 没有 `ShaderMask`/`BlendMode.dstIn`，无法对子树做 alpha 渐隐。
- 近似方案（按代价排序）：
  1. 上下各叠一个 `Rectangle`，背景用 `@linear-gradient` 从“页面底色”渐变到透明。**要求背景是纯色**；sylvakru 的 vivid 主题是模糊封面，叠色会露出色差。
  2. 把模糊封面预先烘焙成图片（Rust 侧高斯模糊 + 缓存），渐变遮罩用同图局部颜色，仍然难完全贴合。
  3. 放弃淡出，只做硬裁剪（横屏版 sylvakru 本来就没有淡出，可接受）。
- 注意：`@linear-gradient` 只能用于 `background`，不能用于文字/内容。

### 9.7 缩放 1.05 / 0.95

- Slint 1.x 支持 `transform-scale-x/y` 与 `transform-origin-x/y`（`compat-1-2` 下可用），可以按行的对齐方式设 origin（左/中/右）。
- 若不想依赖版本差异：用 `font-size` 过渡 + 行高重算。缺点：会触发布局重排，中文长行可能抖动，且 1.05 的字号在小数点上会取整。
- 更稳的折中：只对当前行做 `opacity` + `font-size` 的固定两档（无动画），或对 `scale` 做 300ms `ease-out` 补间。

### 9.8 点击 vs 拖动

- Slint 的 `TouchArea.clicked` 在“按下-移动-松开”后也可能触发；放在 `Flickable` 里时，拖动会被 Flickable 抢走，但滚轮/触摸的边界情况需要自己判。
- 建议：
  - 记录 `pressed` 位置，`moved` 超过阈值（如 6px）就标记 `dragged`，`clicked` 里检查该标记；
  - 行点击只在 `line.time >= 0` 时 seek（Yotium 已这样做，`ui/app.slint:3239-3243`）；
  - sylvakru 的 +1ms 偏移可以照抄：`seek(start + 0.001)`，避免落到上一行末尾。

### 9.9 交互差异（与 sylvakru 对齐时需要删/加的东西）

- sylvakru **没有**悬停浮层；Yotium 现在有（`ui/app.slint:3270-3297`，深色胶囊 + 时间 + 完整文本）。这是 Yotium 的增强，不是 sylvakru 行为；若目标是“还原”，应移除或改为仅时间提示。
- sylvakru **没有**长按；Yotium 也没有，保持一致。
- sylvakru 单击 = seek；Yotium 现在也是（`lyric-seek`，`src/main.rs:2206-2219`），但参数是秒（float），注意 +0.001。
- sylvakru 的手滚恢复是 2s 解锁 + 下次换行回中；Yotium 是 5s 定时恢复（`src/main.rs:5506-5528`）。两者可二选一，但不要同时存在两套计时器。

### 9.10 背景与封面

- sylvakru vivid 主题 = 封面铺满 + 30px backdrop blur + 主色 72% 蒙层（`α=180`）。Slint/femtovg **没有背景模糊滤镜**，需要 Rust 侧预模糊，或像 Yotium 现在这样用中性灰遮罩（`ui/app.slint:2943` 注释）保证可读性。
- sylvakru 封面是“静止圆角方形”（圆角 = 尺寸 × 5%，`elevation 15`），**没有黑胶旋转**；Yotium 的黑胶模式是自有设计，不要把它当成 sylvakru 规格。

### 9.11 性能

- 行级高亮要“只在换行时更新”，不要每帧重写 `lyrics` 模型；sylvakru 用 `lyricsActiveIndicesNotifier` 做到了这点（`audio_handler.dart:57-60`）。
- Slint 里等价做法：`lyric-index` 标量属性 + 行内绑定表达式（Yotium 已这样做，`ui/app.slint:2338`、`3220-3224`）。
- 逐字 wipe 若逐帧改“裁剪宽度”，只改一个 `length` 属性即可，不要动 model。
- 不要为了波浪每帧重排整个 `for` 循环；Repeated 元素数量大时，逐行属性写入是 O(n)。

### 9.12 与 Yotium 现状的差距表

| 维度 | sylvakru | Yotium 现状 | 建议 |
|---|---|---|---|
| 锚点 | 行顶 25%（展开）/ 40%（折叠） | 垂直居中（`app.slint:3188-3199`） | 改为行顶锚点，首尾 padding |
| 跟随动画 | 临界阻尼弹簧 ω=11 | 220ms `ease-out` 补间（`app.slint:2348`） | Rust 16ms 弹簧 |
| 行级波浪 | 40ms/行，上限 600ms | 无 | 第二期再做 |
| 手滚恢复 | 2s 解锁，下次换行回中 | 5s 后恢复跟随 | 明确选一套 |
| 行样式 | 当前满色 / 其余 50%，1.05/0.95 | 19/13/14px + 三档颜色（`app.slint:3220-3224`） | 改成两档 + 字号公式 |
| 字号 | 16 + 偏移 + 展开加成 + 桌面自适应 | 固定 19/13/14 | 引入公式 |
| 桌面自适应 | 有 | 无 | 可选 |
| 逐字 | 当前行 token 硬切 wipe | 无（解析器也只保留行级，`src/metadata.rs:111-161`） | 先扩解析器 token，再渲染 |
| 边缘淡出 | 竖屏 10%/20% | 无 | 可选，纯色背景时用渐变遮罩 |
| 悬停浮层 | 无 | 有胶囊浮层（`app.slint:3270-3297`） | 若追求还原则移除 |
| 对唱左右 | TTML agent 推断 | 无 | 数据层可选 |
| 翻译行 | 支持 | 无 | 数据层可选 |

---

## 10. 验收清单

- [ ] 1280×800 窗口，展开页：当前行字号 ≈ 29.75px、行顶距歌词视口顶 ≈ 25%。
- [ ] 当前行 1.05、其余 0.95，切换时 300ms 过渡，且不引起整页抖动。
- [ ] 非当前行颜色与当前行同色、alpha = 0.5（不是换一种灰）。
- [ ] 换行时是“弹簧滑过去”，不是固定时长线性滚动；快速连切 5 行不出现回弹突变。
- [ ] 手动滚走 2s 后不立刻回中；下一次换行时动画回中（sylvakru 语义）。
- [ ] 切歌：先清空高亮，再瞬移到第一行，不出现旧歌行残留。
- [ ] 暂停：逐字进度冻结；恢复后从正确位置继续，不出现跳字。
- [ ] 拖动进度条：拖动中歌词不动；松手后按“近距/远距”规则滚动。
- [ ] 点行 seek 到 `start + 1ms`，不会错误回退到上一行。
- [ ] 最后一行能滚到锚点（首尾 spacer 生效），首行同理。
- [ ] 竖屏（若移植）：顶部 10%、底部 20% 淡出，中间不透明。

---

## 附录 A：参数速查

```jsonc
{
  "anchor": { "expanded": 0.25, "collapsed": 0.40 },
  "spacer": {
    "top": { "expanded": 0.25, "collapsed": 0.40 },
    "bottom": { "expanded": 0.65, "collapsed": 0.45 }
  },
  "font": {
    "base": 16,
    "expandedBonus": { "desktop": 8, "mobile": 16 },
    "userOffsetStep": 2,
    "desktop": {
      "paddingV": "15 + (H-700)*0.025",
      "fontOffset": "clamp(min((H-700)*0.075, (W-1050)*0.025), 0, inf)"
    },
    "padding": { "expanded": "LTRB(25, padV, 30, padV)", "collapsed": "V5 H15" },
    "translateSizeDelta": { "expanded": -8, "collapsed": -4 }
  },
  "color": {
    "currentAlpha": 1.0,
    "otherAlpha": 0.5,
    "translateAlpha": 0.5,
    "karaokeUnplayedAlpha": 0.5
  },
  "scale": { "current": 1.05, "other": 0.95, "durationMs": 300 },
  "spring": {
    "omega": 11.0,
    "settleErrorPx": 1.0,
    "settleVelocityPxPerSec": 10.0,
    "dtClampSec": 0.032,
    "animateFractionOfFrame": 0.9,
    "stalledFrames": 5
  },
  "wave": { "staggerMs": 40, "maxDelayMs": 600, "drainMs": 700, "maxSamples": 110 },
  "scroll": {
    "userDragReleaseMs": 2000,
    "farScrollMs": 600,
    "farScrollCurve": "easeInOutCubic",
    "physics": "ClampingScrollPhysics"
  },
  "fade": { "portraitTop": 0.10, "portraitBottom": 0.20 },
  "seekOffsetMs": 1
}
```

## 附录 B：源码位置索引

| 主题 | 文件:行 |
|---|---|
| 歌词行组件/样式/点击 | `lib/base/widgets/lyric_list_view.dart:454-609` |
| 弹簧/波浪/滚动手势 | `lib/base/widgets/lyric_list_view.dart:34-446` |
| 逐字渲染 | `lib/base/widgets/lyric_list_view.dart:611-762` |
| 索引与活跃集合 | `lib/base/audio_handler.dart:55-60`、`221-284` |
| seek 与切歌 | `lib/base/audio_handler.dart:784-792`、`909-916` |
| 解析（LRC/TTML） | `lib/base/services/lyric.dart:101-739` |
| 竖屏布局/淡出 | `lib/portrait_view/pages/portrait_lyrics_page.dart:191-394`、`848-887` |
| 横屏布局 | `lib/landscape_view/pages/landscape_lyrics_page.dart:74-203` |
| 路由转场 | `lib/base/utils/dynamic_lyrics_page_route.dart:8-49` |
| 颜色体系 | `lib/base/services/color_manager.dart:145-168`、`lib/base/utils/contrast_color_generator.dart:13-41` |
| 进度条拖动 | `lib/base/widgets/seekbar.dart:144-187` |
| 设置持久化 | `lib/base/data/setting.dart:104-126`、`lib/base/widgets/settings_list.dart:617-634` |
| 迷你窗复用 | `lib/mini_view/mini_view.dart:107-123` |
