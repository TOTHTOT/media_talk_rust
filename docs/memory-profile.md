# 通话内存分析 (Windows)

> 2026-12-02，Windows 11，debug 构建，GStreamer 1.28.6，对端 1002（1280×720）。
> 结论：通话后多出来的内存主要不是帧、不是模块、不是线程，而是
> `uridecodebin3` 自动选中的 D3D12 硬解留下的 surface 池。默认改走软解后，
> 稳定占用从 109.5MB 降到 68.9MB。

## 1. 先分清四个"内存"

任务管理器"内存"列是**专用工作集**，不是提交量，也不含共享 DLL 代码页：

| 口径 | 含义 | 含 DLL 代码页 | 含已换出页 |
|---|---|---|---|
| Working Set | 驻留总页（私有 + 共享） | 是 | 否 |
| Private Working Set（任务管理器"内存"） | 驻留私有页 | 否 | 否 |
| Private Bytes / 提交大小 | 已提交私有页 | 否 | 是 |
| Virtual | 保留地址空间 | — | — |

所以"哪个模块占了 110MB"这个问法在任务管理器口径下没有答案：
DLL 代码页是共享页，不计入。实测 `Image` 私有部分只有 3~5MB。

## 2. 分阶段实测（D3D12 硬解，修复前）

同一进程，单位为 MB：

| 阶段 | WS | 提交 | 私有工作集 | 线程 | 句柄 |
|---|---|---|---|---|---|
| 启动 4s | 160.6 | 93.7 | — | 47 | 1405 |
| 启动稳定 15s | 147.7 | 79.9 | **53.1** | 37 | 1381 |
| 通话中 | 289.3 | 243.2 | **172.0** | 89 | 1589 |
| 挂断 +2s | 256.0 | 195.2 | **137.0** | 51 | 1522 |
| 挂断 +122s | 226.9 | 167.2 | **109.5** | 46 | 1513 |

连续三通的稳定值：`109.7 / 111.2 / 110.0`，句柄 `1526/1527/1519`，
线程 `49/48/43`——**不随通话次数增长，不是泄漏**。

## 3. 多出来的 56.4MB 是什么

`109.5 − 53.1 = 56.4MB`，按私有区大小分桶：

| 区域大小 | 空闲 | 通话后 | 增量 |
|---|---|---|---|
| 8-16MB | 1 个 / 0.0 | 6 个 / 24.0 | +24.0 |
| 4-8MB | 4 个 / 6.9 | 6 个 / 25.3 | +18.4 |
| 2-4MB | 8 个 / 18.9 | 12 个 / 16.2 | −2.7 |
| 1-2MB | 18 个 / 13.7 | 18 个 / 15.0 | +1.3 |
| 0.5-1MB | 15 个 / 3.3 | 28 个 / 9.3 | +6.0 |
| <0.5MB | 401 个 / 9.7 | 624 个 / 18.8 | +9.1 |
| Image 私有 | 3.0 | 4.9 | +1.9 |

大块具体是三个 **8.00MB**（地址相邻、跨通话复用）+ 一个 7.63MB + 两个 ~6.3MB。

同时：

- 模块代码页（共享）`66.1 → 90.3MB`：avcodec、gstreamer、x264、
  Intel D3D 驱动。**不在任务管理器那一列**，进程退出前不卸载。
- 线程栈总共 `1.5~2.9MB`，可以忽略。

## 4. 根因：D3D12 硬解

`uridecodebin3` 在 Windows 上自动选了 `d3d12h264dec`：

```text
Factory   : d3d12h264dec
Rank      : primary + 2 (258)
Long-name : Direct3D12/DXVA H.264 Intel(R) UHD Graphics 770 Decoder
```

即使源只是 `assets/oceans.mp4`（352×288 CIF），它也会建立一组 8MB 的
D3D12 surface/资源池。解码器销毁后这些页留在堆和驱动里，就是回不到
初始值的那部分。

### 4.1 为什么是 40MB，而且与分辨率无关

两条路径的分配模型完全不同：

```text
软解 avdec_h264:
  每帧按实际尺寸分配 (CIF 0.15MB / 720p 1.4MB)
  帧随 GstBuffer 释放, 不需要 GPU 设备或 surface 池

硬解 d3d12h264dec:
  创建 D3D12 设备 + 命令队列 + 描述符堆
  再向驱动要一组解码 surface, 驱动按自己的粒度分配 (这里是 8MB 一段)
  池子按驱动/协商上限建, 不随 CIF 源缩小
```

省掉的 40MB 正好对上那几个固定块：

```text
3 × 8.00MB   = 24.0   驱动资源堆段
7.63MB       =  7.6   解码/转换池
6.34 + 6.38  = 12.7   输出帧池
──────────────────────
合计          ≈ 44MB   (稳定值 109.5 -> 68.9, 降 40.6MB)
```

判定它们不是帧的依据：对端 720p 的 tap 帧是 3.52MB，本地源是 CIF，
而这三个块是**精确的 8.00MB**，跨三通电话地址不变。帧会随分辨率变，
驱动堆段不会。

解码器销毁后它们不立即消失，原因有三层：

1. `gstd3d12` 的 D3D12 设备是共享/全局的，解码器销毁不等于设备销毁；
2. 驱动释放资源是异步的，实测 20~90 秒（见第 5 节）；
3. 释放后块回到 Windows 堆空闲链表，堆不 decommit，下一通继续复用。

一句话：**省下的不是解码算力，而是不再向 Intel 驱动要一组 8MB 粒度的
D3D12 surface 池。**

A/B 对照（同一对端、同一路径）：

| | 硬解（修复前） | 软解（修复后） |
|---|---|---|
| 通话中私有 | 182.1MB | 144~153MB |
| 挂断稳定 | 109.5MB | **68.9MB** |
| 提交 | 167.2MB | 113.8MB |
| 8MB 块 | 3 个 | 消失 |
| 发送解码 | d3d12h264dec | avdec_h264 |

对端视频（1280×720）一直走 `avdec_h264`，不受影响；tap 一帧 3.52MB
（`video tap first frame width=1280 height=720 stride=5120`），不是 8MB 块。

## 5. 为什么回不到启动值

修完之后 `68.9 − 53.1 ≈ 16MB`，剩下的是接收侧解码/转换/tap 池的正常
高水位。再往上还有两类一次性成本：

1. **堆高水位**：帧缓冲释放后块回到空闲链表，Windows 堆不立即 decommit。
2. **驱动延迟归还**：挂断后约 16MB 的 `PAGE_NOCACHE` 区域会在 20~90 秒后
   才释放（实测三次分别是 <2s、~30s、34~94s），所以"挂断后"这个时刻的
   读数不可比，应统一取挂断 120s 后的值。
3. **DLL 代码页**：媒体 DLL 一旦加载就不卸载（共享页，约 +24MB WS）。

只有重启进程能回到 53MB。

## 6. 修复

`ipcam-gst` 初始化时把 D3D11/D3D12 解码器的 rank 降到 `NONE`：

```rust
fn demote_hw_decoders() {
    if std::env::var_os("DMAKE_HW_DECODE").is_some() {
        return; // 需要硬解时设置该变量
    }
    let registry = gst::Registry::get();
    for name in ["d3d12h264dec", "d3d11h264dec", "d3d12h265dec", "d3d11h265dec"] {
        if let Some(feature) = registry.lookup_feature(name) {
            feature.set_rank(gst::Rank::NONE);
        }
    }
}
```

- 默认软解，内存优先；`DMAKE_HW_DECODE=1` 可恢复硬解。
- 代价是 CPU：真实 1080p 相机源软解会比硬解吃 CPU，板端应走 MPP，不受此影响。
- 生效时机是首次 GStreamer 初始化（第一通电话或监控页），不是进程启动。

## 7. 复现与测量

```powershell
# 1) 区域级: 私有工作集按大小分桶 + 大类 (Private/Image/Mapped)
powershell -File scripts/mem/mem_regions.ps1 -Name media_talk_rust

# 2) 模块级: 每个 DLL 的驻留代码页
powershell -File scripts/mem/mem_modules.ps1 -Name media_talk_rust

# 3) 线程级: 线程名、起始模块、栈提交/保留
powershell -File scripts/mem/mem_threads.ps1 -Name media_talk_rust

# 4) 时间序列: ws_priv / commit / ws / threads / handles
powershell -File scripts/mem/mem_watch.ps1 -Seconds 300
```

判读：

```text
ws_priv ≈ 任务管理器"内存"
commit 跟着一起降  → 真的 decommit
只有 ws 降          → 工作集被修剪，页还 committed
Image 稳定 3~5MB    → 模块不是私有内存的大头
```

## 8. 没走通的两条路

- **UMDH / UST**：Debugging Tools 已装，但这版 Windows 的 user-mode stack
  trace database 不记录分配栈（连 `ping` 都全是 `BackTrace0`），
  改 `StackTraceDatabaseSizeInMb` 到 256MB 也无效。
- **WPR HeapSnapshot**：空闲快照能拍，但快照后目标进程会消失
  （无崩溃日志），不适合这个程序；分析还要走 WPA GUI。

最终归因靠的是 A/B（硬解 vs 软解）+ 区域大小/时机，而不是分配栈。
