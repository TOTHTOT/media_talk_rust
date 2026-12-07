# 踩坑笔记

按子系统记录开发中真实踩过的坑：现象 → 根因 → 解法。每条都对应一次实际的
调试或重构（git 历史可查），不是事后总结的正确废话。

## 流媒体链路：fMP4/MSE 为什么是死路

**现象**：最初方案是 GStreamer 解复用后打成 fMP4 分片，WebSocket 推给浏览器，
前端用 MSE（MediaSource Extensions）喂 `<video>`。问题连环爆：

- `InvalidStateError: Failed to execute 'addSourceBuffer' on 'MediaSource'` ——
  在 `readyState` 不是 `open` 时调了 `addSourceBuffer`（web/play.js）
- 修好状态机后又出 `SourceBuffer error`，画面概率性花屏
- 延迟稳定一秒多，摄像头就在旁边也降不下去

**根因**：MSE 的延迟大头在浏览器侧——`SourceBuffer` 有内部缓冲，且 fMP4 分片
本身以"片段"为单位交付，天然攒延迟。花屏则来自 fMP4 muxer 细节没完全对齐
ISO 14496 与浏览器 MSE 的私有要求（init segment、timestampOffset）。

**解法**：整条链路切换为 WebRTC（`webrtcsink`，commit `3d4f9b2`）。WebRTC 是
为实时通话设计的：RTP 直推、jitter buffer 极小、浏览器硬解零缓冲，延迟降到
肉眼无感。**教训：浏览器里"低延迟直播"只有 WebRTC 一条路，MSE/FLV 都是
伪低延迟方案。**

## GStreamer

### webrtcsink 信令配置的两套属性别搞混

`webrtcsink` 连"别人起的信令服务器"要走 `signaller` 子对象的 `uri` 属性：

```rust
let signaller = ws.property::<gst::glib::Object>("signaller");
signaller.set_property("uri", format!("ws://{host}:{port}"));
```

而 `signalling-server-host`/`signalling-server-port` 是"让 webrtcsink 自己起
服务器"的模式用的。本项目是进程内共享服务器
（`ensure_signalling_server()`，幂等，ws://0.0.0.0:8443），多个 webrtcsink
实例连同一个地址不会重复开端口。浏览器侧靠 `meta,name=<stream_name>` 匹配
producer。

### pad-added：rtspsrc 每路媒体打一次回调

`rtspsrc` 是动态元件，SDP 里有几路媒体（音频/视频）就会触发几次
`pad-added`。在回调里按 caps 的 `media=(string)video/audio` 分流到各自的
depay → parse 链。**相机没有音轨时就只会来一次 video pad**——日志里
"stream has no audio track" 是正常分支不是错误。

### 视频回调按整 AU 交付，别自己拼 NAL

早期版本把一个个 NAL 单元抛给上层，下游要自己维护"哪些 NAL 属于同一帧"
的重组状态机。后来改为在 `h264parse` 输出侧按 access unit（AU，一帧的完整
NAL 集合）一次交付，删掉了整个重组状态机（commit `b97cf8c`）。**教训：
GStreamer 的 parse 元件已经帮你组好帧了，别在下游重复造轮子。**

### tee 分流：主链路不加 queue，支路必须 leaky

GUI/分析模块要原始帧时，`parse` 后接 `tee` 分路（commit `213c87d`）：

- 一路**直推 webrtcsink**，不加 queue，保持低延迟
- 一路 `queue(leaky) → decode → videoconvert → appsink` 交给回调（RawTaps）

支路的 `queue` 必须设 leaky（满了丢帧而不是反压），否则 GUI 消费慢会反过来
拖住整条管线——tee 的下游任意一路阻塞，所有路都阻塞。

### 浏览器 WebRTC 音频只认 Opus

相机出来的音频（G.711/AAC）不能直接进 webrtcsink，浏览器 WebRTC 音频强制
Opus。中间要过一次 `opusenc` 转码（commit `7296d60`）。

### AAC 有两种 RTP 封装：LATM 与 MPEG4-GENERIC 的 depay 不同

现象：ffmpeg → mediamtx 转发的 AAC 流，ingest 日志报
`link_audio failed ... failed to link rtspsrc pad to branch: Pads do not
have common format`，web 支路无声（视频正常）。

根因：AAC 在 RTP 上有两种封装——MP4A-LATM（RFC 3016，海康/大华相机常用）
和 MPEG4-GENERIC AAC-hbr（RFC 3640，ffmpeg/mediamtx 默认）。
`AudioCodec::from_name` 把两者都识别成 `Aac`（ipcam-core lib.rs），但
ingest `audio_codec()` 一律给 `rtpmp4adepay`（只认 LATM caps），
遇到 MPEG4-GENERIC 的 pad 就 link 失败。

解法：监控页本地查看模式（webrtc=false + AudioOutput::Disabled）音频轨直接
忽略，不受影响；web/喇叭支路要带 AAC 声音需按 `encoding-name` 选
`rtpmp4gdepay` + `aacparse`，未修（真实相机普遍发 LATM，暂不阻塞）。

### Windows 开发环境

- 每条 cargo 命令前都要：
  `export PATH="/d/Soft/gstreamer/1.0/msvc_x86_64/bin:$PATH"` +
  `export PKG_CONFIG_PATH=".../lib/pkgconfig"`
- 启动日志里 `giolibproxy.dll 找不到指定的模块` 是 GStreamer 官方安装包的
  已知无害警告，不影响功能，忽略
- 早期 gst 是可选 feature（`#[cfg(feature = "gst")]`），后来改成无条件依赖
  并删掉所有 cfg 门槛（commit `a2b1048`）——功能开关带来两套编译路径，
  维护成本大于收益

## SIP（ipcam-sip）

### 注销 = 再发一次 REGISTER 且 Expires: 0

SIP 没有独立的注销消息（RFC 3261 §10.2.2）。关停时 best-effort 发
Expires:0 让服务器立刻删绑定，否则等自然过期期间，来电还会往死地址转发。

### cancel 之后包还发得出去，但收不到响应

`CancellationToken` 取消后 rsipstack 的收包循环就停了，但 UDP socket 发送
路径没有 cancel 检查——注销包发得出去，只是等不到 200 OK。所以注销要套
`timeout(2s)` 兜底，不能把关停流程卡死。

### 已知未修：注册竞态

stop 若抢在首个 REGISTER 的 200 OK 被处理之前，`registered` 还是 false，
注销整段被跳过 → 服务器上绑定残留到自然过期。低危（窗口只有几十毫秒），
已记录待修。

### rsipstack 不采纳 200 OK 里 Contact 的 expires

续期间隔不能直接用 `registration.expires()`：我们把有效期放在 Expires 头
而非 Contact 参数，rsipstack 读 Contact 永远落空到默认值 50s。显式配了
duration 就以它为准（lib.rs `register_cycle` 注释）。

### 鉴权类失败不要重试

401/403/404 重试无意义直接永久失败——401 的 digest challenge 已由
rsipstack 内部处理过，走到这还是 401 就是凭据错。其余（超时/5xx）走
1s→30s 指数退避。

### SDP 不手拼，类型化 + round-trip 测试

`sdp-rs` 的 `SessionDescription` 实现 `Display`/`FromStr`：构造完
`to_string()` 发出去，收到 answer `try_from` 读回来。注意 `times` 字段是
`Vec1`（非空 Vec）——SDP 强制至少一条 `t=` 行，构造时漏了序列化出来就是
非法报文。防御手段是 round-trip 单测：构造 → 序列化 → 必须能解析回来。

## SIP 视频通话媒体面 (rtp_send)

这一节来自让门口机出画面的完整排查 (commits `e667aa4` → `4652edd`),
症状演进: 黑屏无日志 → 有声音没画面 → 出画面. 排查方法本身就是收获:
**本地 loopback 集成测试 + python 脚本抓 UDP 解析 RTP 包**, 不等设备就能
验证码流形状.

### bus.iter() 提前结束 ≠ 流结束

**现象**: 发送管线启动后几十毫秒内被神秘拆掉, stats 永远 0 包, 时好时坏.

**根因**: bus 线程写 `for msg in bus.iter()`, 指望只在 EOS/Error 时退出.
但 `Iter::next` = `gst_bus_timed_pop`, **bus 进入 flushing 状态同样返回
None** — 而管线启动做状态切换时 bus 会短暂 flushing. 线程误以为是流结束,
反手 `set_state(Null)` 把刚起起来的管线杀了 (commit `e667aa4`).

**解法**: bus 线程只看 EOS/Error 打日志, 不碰管线状态; 收尾统一由
`RtpSender::stop()`/Drop 负责. **教训: GStreamer 里任何 "读到结束" 的
循环, 退出条件都要区分 "消息说结束" 和 "迭代器本身结束".**

### 回调捕获 pipeline 强引用: stop 后端口/socket 不释放

**现象**: 第一通挂断后拨第二通, 日志出现:

```text
WARN call_ui::session::types: preferred RTP ports unavailable,
  fall back to ephemeral
  error=Error binding to address 192.168.11.17:40000:
  通常每个套接字地址(协议/网络地址/端口)只允许使用一次。
  requested=RtpPorts { audio: 40000, video: 40002 }
  actual=RtpPorts { audio: 55719, video: 55720 }
```

SDP offer 从配置的 40000/40002 退回临时端口. 而且 `Terminated` 之后
5 秒还能看到上一通的 `rtp receiver stats`, 说明旧媒体管线并没有真正结束.

**根因**: 发送/ICE 媒体为了让动态 `pad-added` 回调能往 pipeline 里加
发送链, 捕获了 pipeline 的强引用:

```rust
// rtp_send/sender.rs
let pipeline_cb = pipeline.clone(); // Arc<gst::Pipeline>
plug_uri_source(pipeline, &uri, TrackKind::Video, move |pad| {
    link_video_send_chain(&pipeline_cb, &pad, ...)
})?;

// ice_media.rs
let pipeline_cb = pipeline.clone(); // gst::Pipeline (GObject ref)
plug_uri_source(pipeline, &uri, TrackKind::Video, move |pad| {
    link_video_send(&pipeline_cb, &pad, ...)
})?;
```

回调被挂在 pipeline 内部的 `uridecodebin3` 上, 于是形成:

```text
pipeline -> element -> 回调 -> Pipeline -> element -> ...
```

`RtpSender` / `IceMediaHandle` 的 Drop 只释放自己持有的那份引用;
元素回调里的强引用还在, Arc/GObject 引用计数永远不归零. pipeline 不
析构, `udpsink` / `nicesink` 就不会 dispose, 它们 `"socket"` 属性引用的
GSocket 也不会释放, 端口于是被永久占住. **`set_state(Null)` 只是停止
流, 不会打破引用环, 也不会销毁元素.**

**为什么之前没发现**: 单通测试只验证"能打通", 不检查挂断后端口是否
释放; 泄漏本身不报错, 只有下一通重新绑定同一端口才暴露. 另外 Rust 的
`Arc` 与 GObject 的 refcount 是两层计数, `pipeline.clone()` 看起来像
普通共享, 实际很容易在回调边界形成环.

**解法** (commit `7c03893`):

- 发送回调不再捕获强引用:
  - `Arc<gst::Pipeline>` 用 `Arc::downgrade`;
  - `gst::Pipeline` 用 `gst::glib::WeakRef`.
    回调触发时 `upgrade()`, 取不到就返回错误.
- `stop()` 在 `set_state(Null)` 后调用 `pipeline.state(1s)` 等切换完成;
  ICE 路径必须先等 pipeline 到 Null 再 `agent.close()`, 否则
  `nicesink`/`nicesrc` 的流线程可能还在引用 agent.
- bus 线程不要用 `bus.iter()` 永久阻塞, 改 `timed_pop(200ms)` +
  `stop_flag` 轮询; stop 后最多 200ms 退出, 避免拖住 pipeline 释放.
- 接收器只有录像 (`path.is_some()`) 才等 5s EOS 冲刷 muxer; 普通通话
  直接切 Null, 避免 5s 等待拖住 socket 释放.

**排查方法**:

- 连续拨两通, 第二通日志应重新出现
  `recv sockets bound at requested ports ... actual=40000/40002`.
- 挂断后 `netstat -ano | findstr :40000` 检查本进程是否仍占端口.
- 看到 `preferred RTP ports unavailable` 先区分: 端口真的被别的进程
  占了, 还是上一通 pipeline 没析构.

**教训**:

- 给 GStreamer 元素的回调捕获 pipeline/父 bin 时, 默认用 Weak;
  元素生命周期由 pipeline 管, 回调再强引用 pipeline 就是环.
- `set_state(Null)` ≠ 析构. 要释放端口/agent, 必须保证 pipeline 引用
  计数归零; 需要异步状态切换时, `stop()` 要显式等待.
- 资源泄漏最好用"资源能否再次申请"做回归检查, 比看日志里有没有报错
  更可靠.

### SPS/PPS 必须按秒级周期重发

**现象**: 信令全通, 设备端连视频解码器都不初始化 (日志里没有
`VideoDecoder::open2`).

**根因**: 设备回完 200 OK 才开收包 socket, 而我们接通瞬间就开始发, 开头
那串 SPS/PPS 基本必丢. 嵌入式解码器收不到参数集永远起不来. 抓包确认
SPS/PPS 全程只发了一次.

**解法**: `rtph264pay config-interval=1` — payloader 缓存见过的参数集按
秒级随 RTP 重发, 与 IDR 位置无关 (commit `988553f`). 注意是设在
**payloader** 上, h264parse 的 config-interval 只在 IDR 边界插入, 稀疏
IDR 的片源救不了场.

### 嵌入式设备不认 FU-A 分片

**根因**: 对照 Linphone 成功通话的设备日志, 关键差异是我们的 offer 写了
`packetization-mode=1` 且实际发 FU-A 分片包, Linphone 不写 (mode 0,
单 NAL). 设备的 RTP 接收器不认 FU-A, 大 NAL 全丢.

**解法** (commit `ac06371`):

- offer 的 fmtp 不写 `packetization-mode` (回落 mode 0)
- 片源重编码 `-x264-params slice-max-size=1300`, 每个 NAL 小于 MTU,
  从源上消除分片需求
- 顺带把测试片源从 960x400 降到 352x288 (CIF): 设备 answer 里有
  私有扩展 `a=ex_fmtp:96 2CIF=1`, 超出 2CIF 的分辨率解不动

### h264parse 转 annexb 会偷偷插 AUD

**现象**: 抓包发现线上每帧多一个 AUD (NAL type 9), 而源文件里根本没有.

**根因**: mp4 (avcC) → byte-stream 转换时 h264parse 给每个 AU 插 AUD.
部分嵌入式设备的解析器不认 AUD.

**解法**: 去掉强制 byte-stream 的 capsfilter, avc 直接喂 rtph264pay
(它本来就支持 avc 输入), 不转换就不插 AUD (commit `ac06371`).

### offer 必须包含对端偏好的编码 — 协商一致性才是黑屏的根

**现象**: 视频码流形状全部修对之后 (分支 3, commit `ac06371`), 设备
依然必黑屏; 只改音频协商的分支 4 (commit `4652edd`) 必出画面; 手机
Linphone 拨打每次都成. 分支 3 和分支 4 线上差异只有音频.

**排除实验**: 在分支 4 基础上故意发错包 — 发送 pt 写成 answer+1
(pt 1), PCMU 映射成 PCMA 编码 — 画面照出. 证明设备**不校验收到的
音频包**, "发错包打爆对端音频线程"的方向整体排除.

**根因** (双向实验确认): 这台设备是非标实现 — 无论 offer 给
什么, answer 永远选 PCMU (pt 0). answer 里出现 offer 没有的 pt 本身就
违反 RFC 3264, 设备不在乎. 真正的影响在设备内部:

- offer 含 PCMU: answer(0) 与 offer 一致, 设备音频通路一次初始化成功,
  媒体会话稳定, 视频解码器正常启动
- offer 不含 PCMU (分支 3; 反向验证: 把 offer 改回全 PCMA 必黑, 加回
  PCMU 必亮): answer(0) 与 offer(8) 自相矛盾, 设备音频初始化陷入
  reset 循环 (设备日志 `AudioModule::reset` / `alsa open err` 刷屏),
  全志这套栈的媒体处理是会话级的, 音频线程卡死连带视频解码器起不来
  — 码流形状完全正确也黑屏

即: **让设备活下来的是 offer 的协商一致性, 不是发送内容的正确性.**
分支 4 真正修对的是 offer 加了 PCMU; 按 answer 选编码/pt 是顺手做对的
合规部分 (它决定音质, 不决定视频亮不亮).

**解法**: offer 音频 fmt 列 `0 8` (PCMU 在前, 对齐设备原生
偏好), 发送端按 answer 协商结果选 `alawenc/rtppcmapay` 或
`mulawenc/rtppcmupay`, pt 用 answer 里的值 (commit `4652edd`).

**教训**:

- 调嵌入式对端的黑屏, 别只盯视频链 — 对端媒体是会话级状态机, 一路
  媒体的协商错配能阻塞所有路
- 定位靠"每次只改一个变量"的 A/B 实验, 不靠日志猜测 — 本轮排查中
  两个看似合理的理论 (SPS/PPS 位置不足论, 发送 pt 触发 ortp reset 论)
  都先被写进文档又被实验推翻, 本节是第三个版本

### 联调优先级: 先证明数据离开我们

`rtp_send` 在 payloader src pad 挂 probe 计数, 每 2s 打
`rtp sender stats video_pkts=xx audio_pkts=xx`. 联调先确认数字在涨
(数据离开本端), 再去怀疑 PBX 转发和对端解码 — 顺序反了会在错误的
环节浪费一天.

### 相机源黑屏: 编码前必须归一化成 I420 方像素偶数尺寸

**现象**: GUI 打门口机, 相机源对端全黑屏, 换文件源 (oceans.mp4) 就有
画面; 同一相机源打 answer 端录像却有画面, 摄像头指示灯也亮 — 采集
本身没问题.

**根因** (本机 gst-launch 环回逐段打 caps 定位): 相机出 1280x720 YUY2,
发送链限宽 640 后实际协商出 **640x720 PAR 2/1 Y42B**:

- `videoscale` 不缩高度, 用 `pixel-aspect-ratio=2/1` 代偿宽高比 →
  非方像素
- `videoconvert` 转成 Y42B (4:2:2), `x264enc` 编成 **High 4:2:2 profile**
  — 硬解设备几乎清一色只认 4:2:0, 4:2:2 是广播级扩展, 解不出来就是黑屏

文件源能用只是恰好 352x288 I420, 天然在安全区; answer 端有画面是因为
avdec 软解来者不拒. **教训: 软解对格式几乎不挑, 这类问题只在真实硬解
设备上暴露 — 发送端要永远输出最大公约数格式, 别把源端协商结果原样
喂给编码器.**

**解法** (commit `b158c31`): `videoscale` + capsfilter 常驻 (不再只在
限宽时插), 编码前统一 `format=I420, pixel-aspect-ratio=1/1`, 宽高范围
**步进 2** (`IntRange::with_step(2, max, 2)`).

**二次坑**: 第一版只加 `format=I420, PAR=1/1`, 文件源立刻 0 包 —
oceans.mp4 是 PAR 108/55, 方像素化后 352x288 → 352x**147** 奇数高度,
x264 的 4:2:0 要求偶数宽高, 直接 `Can not initialize x264 encoder`.
步进 2 的范围把奇数尺寸从 caps 交集里排除才修好 (sender 测试抓住的).

**排查方法**: 不等真机, 本地 `gst-launch-1.0 -v ksvideosrc ! <发送链>
! rtph264pay ! udpsink` + 对端 udpsrc→depay→decode→pngenc 环回, 逐 pad
看协商 caps + 读 png 确认画面内容, 一次就能把"格式黑屏"和"网络不通"
分开.

## SIP 接听侧媒体面 (rtp_recv)

接听侧 (answer) 的收流 + 播放 + 录像链路, 排查手段同上: **本地
call↔answer 互打 + GST_DEBUG_FILE 落盘分析**, 不等对端设备.

### 收包统计 probe 挂 udpsrc, 别挂 depay

depay (rtppcmudepay/rtph264depay) 会把多个连续 RTP 包合并成一个大
buffer 输出, probe 挂它后面计数缩水 ~6 倍, 联调时误判"没收到包".
挂 udpsrc src pad 才是真实收包数.

### 中继下来的一路媒体可能全是垃圾包

走 rustpbx 中继的通话, 音频方向实测全是空 payload 的 keep-alive 包
(~1 pkt/s), depay 刷 `Received invalid RTP payload, dropping`, 真音频
一个没有. 表现 = 收包计数 1/s. **这是中继行为不是接收器 bug**, 但
接收器必须能在一路媒体全废的情况下正常工作 (下面三条都是被它逼出来的).

当时"黑屏 + 录像 0 字节"其实是三个问题叠在一起, 对照表:

| 症状                   | 元凶                                                                   | 修复                               |
| ---------------------- | ---------------------------------------------------------------------- | ---------------------------------- |
| 画面黑屏               | autoaudiosink 拿不到数据卡在 preroll (async=true), 整条管道拖在 PAUSED | sink async=false                   |
| 录像 0 字节 (原因之一) | mp4mux 等齐音视频两路才开工, 死音频路把它卡死                          | 换 mpegtsmux                       |
| 录像 0 字节 (原因之二) | tee 分叉后 h264parse 协商出 avc, mpegtsmux 只收 byte-stream            | parse 后 capsfilter 锁 byte-stream |

只修其中一处都不够: 只修 async 录像还是被 mp4mux/格式卡成 0 字节;
只换 mpegtsmux 管道还是被 autoaudiosink 拖住黑屏. 三处都修才同时解决.

### 录像别用 mp4mux, 用 mpegtsmux

**通俗版**: mp4 是个"盒子", 开头/结尾要写一份目录 (moov), 音视频两路
必须都来货它才肯开工; ts 是"流水账" (电视直播同款), 来一包写一包,
不要目录不等齐, 随时掐断都能播. 一路媒体死了, mp4 陪着饿死在 0 字节,
ts 照写不误.

**现象**: 音频路全废时, 视频录像 0 字节 + 播放黑屏, 尽管视频 100 pkt/s
正常进.

**根因**: mp4mux 是 aggregator, 要等齐所有 request pad 都有数据才输出
任何东西; 死 pad 把它卡死, filesink 收不到 buffer 卡在 preroll, 整条
管线永远到不了 PLAYING. 另外 mp4 的 moov 只在 EOS 写, 进程被杀整个
文件作废.

**解法**: 换 mpegtsmux (流式写出, collectpads 不等死 pad, 实测死音频
pad 下视频照常写 600KB+). 音频仍转 opus (TS 不认 G.711). 输出文件改
`.ts`; 要 mp4 就事后 `ffmpeg -i in.ts -c copy out.mp4` 无损转封装.

### 死分支的 sink 必须 async=false

**通俗版**: sink (写文件/显画面/出声这些"终点"部件) 默认有个谨慎脾气:
"先拿到第一帧我才开工" (async=true). 管道像一根水管, 只要一个终点在等
第一帧, 整根水管的水都不流 — 于是死的是收不到数据的音频喇叭, 连累的
是明明有货的视频录像和画面. 关掉 async = 告诉终点"别等了, 直接开工,
有啥干啥".

**现象**: 换成 mpegtsmux 后录像依然 0 字节.

**根因**: gst-launch 二分定位 — tee 播放分支末尾的 sink
(autoaudiosink/fakesink) 收不到数据时, 默认 `async=true` 让它永远卡在
preroll, 整条管线拖在 PAUSED, mpegtsmux 的 src 推不下去. 反直觉的点:
死的是音频播放分支, 饿死的是视频录像.

**解法**: 所有末端 sink 关 async. filesink 直接设; auto*sink 是 bin,
`async` 在 READY→PAUSED 才懒创建的内部真 sink 上, 用 `element-added`
信号逮住它再设 (gstutil `disable_sink_async`).

### tee 分叉后 h264parse 的输出格式必须显式锁 byte-stream

**通俗版**: H264 数据有两种"打包风格": byte-stream 每帧前贴个
`00 00 00 01` 分隔符, 像电报自带分段; avc 则是帧前写长度、参数表放
一边. tee 分叉后解析器自由发挥选了 avc, 但 ts 封装器只认 byte-stream,
对不上就静默拒收. 修法 = 解析器后面加道关卡, 强制只准输出 byte-stream.

tee 下游挂着 avdec (优先 avc) 和 mpegtsmux (只收 byte-stream) 时,
h264parse 可能协商出 avc → mux 那条链 caps 不兼容静默断流. parse 后
加 capsfilter `video/x-h264,stream-format=byte-stream` 锁死, avdec 和
mpegtsmux 都认这个格式.

### tee 分支 queue 必须 leaky

同 ingest 侧教训 (上文), 收端 tee 分叉 (播放/录像) 同样适用: 普通
queue 1s 填满反压 tee, 另一路和整条管线一起冻结 (回归测试
`missing_track_does_not_freeze_other` 守着).

### tap 限宽只写 width 范围 = 画面变形, 必须配 PAR=1/1

**通俗版**: 想省带宽, 让 videoscale 把 720p 缩到 640 宽再喂给界面.
只在关卡 (capsfilter) 上写"宽度不许超 640", 缩放器就耍滑头: 宽度是
压了, 高度一个像素不动 — 320x240 进去 160x**240** 出来, 画面压成
竹竿. 它觉得"宽高比我可以用非方像素 (PAR) 找补, 不算违约". 关卡上
加一句"必须方像素 (PAR=1/1)", 它没退路了才老老实实同比缩高.

**现象**: tap 回调收到的帧是 160x240 (源 320x240 限宽 160), 宽度对
高度没缩, 显示变形. 单测 `video_tap_receives_decoded_frames` 断言
dims 当场抓住.

**根因**: videoscale 缩放宽高各自独立, caps 只约束宽度时它没有缩
高度的义务 — 和发送链当年"限宽 640 协商出 640x720 PAR 2/1"是同一
个坑 (见上文"相机源黑屏"一节), 只是那次它用 PAR 代偿, 这次直接不缩.

**解法**: tap 分支限宽时 capsfilter 同时锁
`pixel-aspect-ratio=1/1` + `width=IntRange(1, max)`, videoscale 被迫
保持宽高比 (320x240 → 160x120). **教训: 给 videoscale 的 caps 约束
必须宽高/PAR 一起想, 只写一半等于把另一半的决定权交给它.**

## 对称 RTP: udpsrc/udpsink 必须共享 socket

**现象**: call-ui 拨打门口机, 对端看/听我们正常 (发送 stats 一直涨),
我们这边永远黑屏无声, 接收 stats `video_pkts=0 audio_pkts=0`. 两个
Linphone 互打、真设备互打都没问题 — 只有我们黑.

**根因**: 非对称 RTP. udpsrc 绑 SDP 声明的端口 (40000/40002) 收包,
udpsink 不 bind、由内核派临时端口 (如 52831) 发包 — 声明端口 ≠ 发包
源端口. 媒体锚定中继 (B2BUA, miuda.ai) 不信任 SDP 里声明的地址
(NAT 后面它本来就是错的), 而是按观察到的发送源 latch 回投 → 对端
媒体全被投到 52831, 那是只发不收的 udpsink 的私有端口, 无人监听.
真门禁设备和 Linphone 默认就是对称 RTP (收发同端口), latch 到的地址
必然就是它们在监听的地址, 所以它们从来没事 — 我们是生态里唯一的
异类. **教训: 过 B2BUA/NAT 的 RTP 端点, 发包源端口 == SDP 声明端口
== 监听端口是事实标准, 不是可选项.**

**解法**: `ipcam_gst::bind_udp_socket` 自绑 socket, 同一个
`gio::Socket` 通过 `"socket"` 属性同时喂给 udpsrc 和 udpsink,
`close-socket=false` 防管线 teardown 误关 (socket 由 session 层持有,
renegotiate 重建管线时复用, 端口在整个 dialog 存续期不变). 端口策略:
主叫永远用临时端口 (offer 自带实际端口, 且避开同机冲突), 被叫优先
配置端口、被占回退临时端口.

**伴生坑 — Windows SO_REUSEADDR**: GStreamer 自建 socket 默认开
reuse, 同机两个进程能"绑上"同一个 UDP 端口, 双方启动都正常, 但
Windows 把单播包全投给先绑者 — 后绑方收端 stats 永远 0 包, 完全
静默. 自绑 socket 时关掉 reuse (`bind(addr, false)`), 端口冲突就变成
启动期的明确报错, 不再是"运行中无声黑屏".

**实现备注**: udpsink/udpsrc 的 `"socket"` 属性要的是 GSocket
(GLib 对象), std 的 `UdpSocket` 塞不进去, 只能用 gio; gio 0.22 的
`gio::Socket` 漏标 Send+Sync (GSocket 官方承诺线程安全), 包了个
`SharedUdpSocket` newtype 手动 unsafe impl, gio 补上标记后可删.

**遗留**: 中继 latch 有会话级缓存 — 修复部署后的第一次拨打若旧会话
latch 未过期可能仍不通, 稍候重拨自愈; 反复 0 包时先看日志有无 bind
失败 WARN, 区分"端口冲突"与"中继缓存".

## RTP 接收音画同步 (待处理)

**现象**: 局域网稳定时音视频可能看似正常, 网络抖动时可能出现音画错位.
`autoaudiosink` 只负责选择音频输出设备并播放, 不会自动与自定义
`video_tap` 做唇同步.

**定位**: 问题在 `ipcam-gst` 的 RTP 接收封装, 不是 GStreamer 底层缺能力,
也不能只在 call-ui 层补救:

- `rtp_recv/receiver.rs` 用两个裸 `udpsrc` 分别收音频和视频, 没有接入
  `rtpbin` 的 jitter buffer / RTP 时间戳 / RTCP 管理.
- `rtp_recv/config.rs` 只有 `video_tap`, 音频直接进 `autoaudiosink`,
  没有统一的音视频同步接口.
- 视频 tap 回调只保留最新帧并立即交给 UI, 没有根据两路 PTS 做播放调度.

**后续方向**: 优先评估用 `rtpbin` 统一接收两路 RTP, 保留现有视频 tap、
对称 RTP socket 和统计能力, 再验证同步精度与额外延迟. 单纯增加一个
`audio_tap` 回调并不能解决问题; 若坚持自定义调度, 必须同时取得两路样本
的 PTS 并统一安排播放. README 已知问题第 12 项在此项完成前保持未勾选.

**2026-12 实测**: `rtpbin` 本身能接收 RTP/RTCP 混流 (RTCP 从
`recv_rtp_sink` 进入, `rtpsession` 自动识别), 不需要自己拆包. 但要让
SR 参与 NTP 对齐, 还必须请求一个空的 `recv_rtcp_sink` pad, 否则
`rtpbin` 不建立 `sync_src` 路径. 发送 mux 用通用 `funnel`, 不要用
`rtpfunnel` (只收 RTP, 会释放 RTCP pad). 详见
[av-sync.md](av-sync.md) 5.7.

**落地**: SIP 普通 RTP 接收 (`RtpRecvConfig.sip`) 与 ICE 媒体
(`ice_media`) 都已接 rtpbin; ICE 发送的 SR、对端 PLI 触发关键帧、
真 BUNDLE 的单 agent/`rtpfunnel` 发送都有无头回归. ICE 视频 tap 已改
`sync=true`. 普通 RTP 发送仍未接 rtpbin, 见 av-sync.md 5.8.

完整机制 (`render_time` 推导、各 sink 的 sync 现状、rtpbin 接线与前提)
见 [av-sync.md](av-sync.md).

## SIP + ICE 互通 (2026-11)

这一轮从"PBX 锚定媒体、SDP 被改写"一路查到"桌面音频 ICE 连通、
视频/手机仍失败", 关键结论按层记录.

### rustpbx: `media_proxy = "none"` 不等于 SDP 透传

**现象**: `[proxy] media_proxy = "none"`, 但 PBX 日志仍是
`has_bridge=true` / `fast-path relay selected` / `strip_a_to_b=true`,
app 收到的 offer 没有 `a=ice-*`.

**根因**: `check_media_proxy()` 第一条是
`if context.dialplan.recording.enabled { return true; }`. 只要
`[recording] enabled = true`, 录音必须抓媒体, PBX 就强制走
MediaBridge, 无视 `media_proxy = "none"`.

**解法**:

- 要 SDP 原样透传: `[recording] enabled = false` +
  `[proxy] media_proxy = "none"`, 重启 rustpbx.
- 要录音: 只能锚定媒体, 不能同时要求 PBX 不碰 SDP; 或只对需要的
  route 开 `recording_policy.enabled=true`, 其余透传.
- `audio_codecs` / `video_codecs` 非空时 bypass 也会重写 fmt 列表;
  透传场景保持注释.
- RWI `originate` 路径 `let use_media_proxy = true;` 是硬编码, 不受
  `media_proxy` 控制; 验证 ICE 要用 SIP INVITE 直呼, 不要走 RWI.

### 动态 PT: Linphone 的 Opus 是 96, H264 可能是 97

**现象**: 收到 Linphone offer `a=rtpmap:96 opus/48000 2`, app 日志
`offer has no Opus/H264 at ICE payload types`, 回退普通 RTP.

**根因**: ICE 门控/媒体链写死 `Opus=111`, `H264=96`, 且要求
audio+video 两路都在. Linphone Desktop 默认 Opus 96; Android 视频
可能 H264 97.

**解法**:

- `IceCodecs { audio_pt, video_pt: Option<u8> }`;
  `offer_supports_ice` / `answer_supports_ice` 返回协商值; 音频必须
  是 Opus, 视频可选.
- `IceMediaConfig` 增加 `audio_pt`/`video_pt`,
  `rtpopuspay`/`rtph264pay` 按协商值设置.
- `negotiate::build_answer` 必须按 codec 生成 rtpmap; 只按 pt 猜会把
  PT 96 写成 `a=rtpmap:96 unknown/8000`. 已加
  `audio_media_description_for_codec`.
- audio-only offer 只建音频 agent; 不再要求 video.

### BUNDLE: 本端是双 agent, answer 不要只声明部分 BUNDLE

**现象**: answer 带 `a=group:BUNDLE as`, `m=audio` 已 Connected,
`m=video` 一直 `Connecting`, `video_pair=None`.

**根因**: app 的 audio/video 各自独立 ICE agent/端口, 无法把 video
塞进 audio 的 BUNDLE transport. 部分 BUNDLE answer 会让 Linphone
把 video 的 ICE 也往 audio transport 上试, video agent 收不到自己的
checks.

**解法**: answer 不写 `a=group:BUNDLE`, 只保留每个 m-line 的
`a=mid` + `a=rtcp-mux` + 自己的 `a=ice-*`/候选, 让两条媒体各走各的
ICE. 真要 BUNDLE 需要单 agent + 单 component + RTP demux, 当前媒体
链没做.

### BUNDLE: answer 必须回写 sdes:mid, RTP 头也必须真的带 MID

**现象**: Linphone 的 offer 带 `group:BUNDLE as vs`, 两条 m-line 都有
`a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid`; answer 同意了 BUNDLE,
却没回 `a=extmap`, 呼叫可能在 ACK 后立刻被挂断, 或媒体建立后对端收不到包.

**根因**: BUNDLE 把音视频合到同一 5-tuple, 对端靠 RTP 头的 MID 把包分回
m-line. 只回 `a=group:BUNDLE`/`a=mid` 而漏掉 extmap, 或 SDP 声明了 extmap
但 payloader 没实际写扩展头, 都会让对端判定 BUNDLE 协商不完整.

**解法**: answer 按 offer 原 ID 回写 sdes:mid; `ipcam-gst` 在 BUNDLE 的
`rtph264pay`/`rtph265pay`/`rtpopuspay` 上挂 `rtphdrextmid`, mid 用
`a=mid` 的值. 缺 sdes:mid 的 offer 不接 BUNDLE, 回退独立 5-tuple.

### BUNDLE: 视频 rtcp-fb 不要整段丢弃

**现象**: offer 的 H264 PT 带 `a=rtcp-fb:97 nack pli` / `ccm fir`,
answer 只保留了 rtpmap/fmtp, 视频异常时对端无法请求关键帧.

**根因**: answer 生成器没有镜像选中 PT 的反馈属性.

**解法**: 只为 answer 选中的 PT 回写本端确实能处理的 `nack pli` /
`ccm fir`; 通用 NACK/REMB 没有实现, 不要回写.

### BUNDLE: 单 component agent 不能直接喂带 component 2 的远端 SDP

**现象**: 本端回答 `a=group:BUNDLE`, 日志却在 `ICE media activation
failed, sending BYE` 前面报 `error=remote SDP rejected`; 对端其实没有
拒绝 answer, 是本端 `nice_agent_parse_remote_sdp` 整份解析失败.

**根因**: 对端即使开了 `a=rtcp-mux`, 仍可能在媒体段里带 component 2
候选. 本端 BUNDLE agent 只有 1 个 component, libnice 遇到不存在的
component 候选会返回 -1, 整个 SDP 被丢弃. 这不是 component 2 候选本身
非法, 而是本地没有对应 component.

**解法**: 喂入前按本地 component 数裁剪远端候选 (只留 component 1).
裁剪后的 blob 必须用 `\n` 分行; libnice 按 `\n` 切分且不 trim, CRLF 会
让候选行最后一个 token 变成 `host\r`, 同样整份拒绝.

### 候选端口递增: 只通告 c= 选定的本机接口

**现象**: answer 里同一 component 1 的 host 候选端口一路递增
(52258/52259/52260...), 每个本机网卡一个端口.

**根因**: libnice 0.1.17+ 会为每个 host 候选分配不同端口; 把所有网卡
都写进 SDP 就会看到端口递增. SIP 的 `c=` 和 `m=` 已经选定了本端地址,
其它接口既不可达也没有必要暴露.

**解法**: gather 后按 `local_ip` 过滤候选: 只保留该地址的 host 候选和
`raddr` 指向该地址的 srflx; 这样 host/srflx 都落在 m= 端口上, 不再
出现同一 component 的多端口候选.

### RTCP mux / component 2: 手机默认 offer 接不住

**现象**: 手机 Linphone offer 没有 `a=rtcp-mux`, 而是
`a=rtcp:53975` + component 2 候选; app 的 ICE agent 只有
component 1, 手机侧 ICE Failed, app 报
`ICE connectivity check failed (peer unreachable)`.

**根因**: `IceConfig { components: 1 }`; `ipcam-ice/src/sdp.rs`
解析/生成只保留 component 1; `nicesink`/`nicesrc` 也只用
component 1. 手机对 component 2 的 checks 没有对应候选/端口.

**解法**:

- 最快: Linphone 开 `Bundle mode` (自动 rtcp-mux; Android:
  Settings → Accounts → 账号 → Account settings → Bundle mode), 或
  provisioning `rtcp_mux=1`; offer 带 `a=rtcp-mux` 后只走
  component 1.
- 要兼容默认 offer: ICE agent 改 `components: 2`, 解析/生成
  component 2 候选, answer 带 `a=rtcp:<port>`, 并为 RTCP
  component 2 建 nicesink/nicesrc (dummy 也要驱动 I/O). 工作量不小.
- 临时跨网可用: PBX `media_proxy = "all"` 做媒体中继 (失去 ICE 透传).

### NAT: ICE 不是 TURN

**现象**: 同机/同网段音频 ICE 能 Connected; 手机跨网段
(`192.168.40.236` ↔ `192.168.11.17`) 报 `ConnectFailed`.

**根因**: 本端只有 STUN, 没有 TURN. ICE 只负责"有路时找路":

- host 候选只适合同 LAN/路由可达;
- srflx 只在 NAT 允许打洞 (cone) 时可用;
- 对称 NAT/防火墙/不同私网之间没有 relay 就无路可走.

**解法**: 同 LAN 验证用 host; 跨 NAT 要 TURN (app 目前
`IceConfig` 只有 stun, 需要加 TURN), 或让 PBX 继续做媒体中继. 不能
因为"开了 ICE"就假设任何网络都能直连.

### Windows ICE 放音: TapOnly 没声音

**现象**: ICE 状态 Connected、stats 有收包, 但 Windows 上听不到对端.

**根因**: `ice_audio_recv()` 非 Linux 返回 `AudioRecv::TapOnly`, 而
`IceCallMedia` 的 `taps.audio` 是 None; 没有消费者, 音频接收分支不建.

**解法**: 非 Linux 改用 `AudioRecv::Auto`, `build_audio_recv` 建
`queue → autoaudiosink` 并 `disable_sink_async`; 与普通 RTP 收端一致.

### ICE 音频源: 不是只有 Mic

**现象**: `--audio-src file:...` 时 `audio_tx=false`, 日志
`audio source is not the mic, audio send disabled`.

**根因**: `IceCallMedia::start` 用 `matches!(cfg.audio_src, Mic)` 决定
`audio_send`; 文件/RTSP 源被排除.

**解法**: `IceMediaConfig.audio_src: Option<TrackSource>`, 支持
Mic/File/Rtsp; `start_ice_media` 按源类型建音频发送支路 (mic 用
`wasapisrc`/`alsasrc`, 文件/RTSP 用 `uridecodebin3`). `LocalCamera`
不是合法音频源, 才禁用.

### ICE 管线启动失败要带 bus 详情

`pipeline.set_state(Playing)` 失败只显示
`Element failed to change its state`; 已在 `ipcam-gst::ice_media` 里
从 bus 取 `Error` 消息, 输出具体 source/sink 和 debug 文本, 并对 URI
凭据脱敏. 排查 Windows mic/autoaudiosink 失败时先看这行.

### 调试入口

- `ICE not connected yet` 现在带 audio/video 各自
  `state`/`selected_pair`.
- `ICE connectivity check failed (peer unreachable)` = agent 进入
  Failed (`IceError::ConnectFailed`), 不是单纯超时; 先看 component 2/
  网络.
- `cargo test -p call-ui --lib session::ice` 覆盖 audio-only Opus 96、
  双 agent 连通、BUNDLE/mid 镜像; `ipcam-gst` 的
  `nice_src_only_receive_connects` 覆盖接收-only nicesrc 也能推进 ICE.

## 优雅关停

全进程共享一棵 `CancellationToken` 树（commit `d0b67c9`）：Ctrl+C/SIGTERM
触发根 token，各子系统（注册循环、流管线、web 服务）共用 token 收尾，二次
信号强退。细节见 [shutdown.md](shutdown.md)。

## Slint UI

这套 UI 用 material-1.1.0 组件库, 有几个反直觉点都实踩过:

- **TextField 的 placeholder_text 不渲染** (组件源码注释自认"误公开,
  已废弃"): 只转发给 accessibility, 界面上看不到. 要提示文案用
  `supporting-text` (输入框下方小字), 别用 placeholder-text
- **VerticalLayout 的 alignment 只管纵轴**: 想水平居中要套一层
  `HorizontalLayout { alignment: center }`
- **ScrollView 里子元素宽度不能以父布局为基准** (`parent.width` 构成
  flickable content-width 绑定环, 编译期报错): 用页面/窗口宽度做基准
- **条件块 (`if`) 内的 id 跨块不可见**: 向导类对话框的步骤间传值要
  快照到外层属性或用 `in-out` + `<=>` 双向绑定
- **ListTile 必须显式定高**: 内部 min_height 与头像盒互为依赖,
  不定死构成绑定环 panic (通讯录 72px / 摄像头列表 56px)
- **弹窗用 Rectangle 覆盖层不用 PopupWindow**: 覆盖层声明在最后自然
  绘制在上层, 根元素 `visible: mode != 0` 控制显隐; 但默认隐藏的
  组件在 slint 预览器里是空白, 可预览性要靠内容组件默认可见

## 环境 / CI

- CI runner 要装 `libgstreamer1.0-dev` + `plugins-base` + `pkg-config`
  （commit `df57ef4`），否则 gst-sys 编译直接挂
- `alsa` 0.9 有 API 漂移，升级要单独验证（commit `fe9ef85`）
- `nix` 启用 fs feature 后 ioctl 调用要包 unsafe 块（commit `d77acc9`）

## 待办

- **RK3566 视频上屏零拷贝路线** (板不在身边, 卡在阶段 2):
  - 阶段 0 ✅ 已完成 (commit `c764e33`): tap 分支限宽缩放 + appsink
    drop, RGBA 带宽 720p 时 ~92MB/s → ~23MB/s
  - 阶段 1: MPP 硬解真接通 (现 `MppDecoder::submit` 是 NoBackend 空壳,
    全链路 avdec 软解), 目标 dmabuf 输出
  - 阶段 2 (**go/no-go, 需上板验证**): femtovg/GL 可用性. 清单:
    1. `ls /dev/dri` 有 card0/renderD128; `dmesg | grep -i panfrost`
       驱动已载 (主线内核 Mali-G52 走 Panfrost, 没有就查内核
       `CONFIG_DRM_PANFROST`)
    2. `eglinfo -B` renderer 带 "Mali-G52" (mesa-utils), 证明 EGL/GLES2
       用户态通
    3. 现有 kms 二进制不用重编 (femtovg 已编进), 直接
       `SLINT_BACKEND=linuxkms-femtovg ./media_talk_rust gui ...`
       界面出来即通过
    - 顺手查 (后续阶段用): `gst-inspect-1.0 glupload` (gst-gl);
      `/dev/rga` + librga. 这两个是用户态包, 自编译 Armbian 未必带
  - 阶段 3: 零拷贝上屏. 优先 dmabuf → gst-gl 直通 (GPU 采样时做
    YUV→RGB, 不需要 RGA); RGA→EGLImage→BorrowedOpenGLTexture 是备选.
    glupload 能用但不是捷径: 它只做上传不做 RGA, 且要 gst-gl context
    与 slint 共享, 复杂度不比手写 EGLImage 低
- **监控页侧边栏缩略图预览** (预留项): 摄像头管理 + 监控页本地查看已落地
  (commit `9049640..b99e8c5`, 计划 `docs/superpowers/plans/2026-10-19-camera-monitor.md`,
  设计文档 `docs/superpowers/specs/2026-10-19-camera-monitor-design.md`) —
  设置页增删/ONVIF 搜索, 监控页侧边栏切换 + ingest 本地模式 (webrtc=false)
  全屏查看. 缩略图预览仍是预留: 每路摄像头一个 VideoFrameSink 属性 +
  低帧率低分辨率 ingest 实例, 接口形态预留但本期不实现; 同文档还预留
  录制/截图/摄像头音频/多路宫格
- 音频 tap 实机验证（168 相机无音轨，需要一台带音频的相机）
- serve.rs 启动日志里 local_ip 的端口硬编码 `:8080`，与实际默认 bind 8081
  不符，未修
- SIP 注册竞态（见上）
