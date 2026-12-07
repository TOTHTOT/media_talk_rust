## 0. 前置确认与 spike

- [x] 0.1 已定：主叫默认非 mux（component 2）
- [x] 0.2 已定：本期只做 PLI/FIR，NACK/RTX 不做
- [x] 0.3 已定：真 BUNDLE 本期做（阶段 F）
- [x] 0.4 已定：TURN 后置，不在本期
- [x] 0.5 已定：发送侧 RTCP SR 必须
- [x] 0.6 已定：只支持 Opus + H264/H265
- [x] 0.7 spike：`IceAgent(components=2)` + `nicesrc(2)` 收 RTCP、`nicesink(2)` 发 RTCP
- [x] 0.8 spike：BUNDLE 单 `rtpbin` session 双 PT/SSRC + `request-pt-map`
- [x] 0.9 spike：主动发 PLI。结论：`rtph264depay request-keyframe` 不自动发 PLI（事件缺 ssrc/payload，且需要源 RTCP 地址）；Phase D 必须做显式桥接
- [x] 0.10 spike：`funnel` + `nicesink`。`funnel`/`udpsink` 与 `nicesink(2)` 已分别验证；组合留 Phase C 回归
- [ ] 0.11 板上复核：1.24.13 的 mux 接收、`funnel` 发送、`nicesrc(2)`、PLI/FIR、`mpph265enc` 收发
- [x] 0.12 真机 1002：非 mux，audio PCMU/8000，video H264，`a=rtcp:6001/6201`；已定门口机只走 SIP，ICE 的 PCMU 后续再评估

## 1. TransportSpec 与 SDP

- [x] 1.1 在 `ipcam-sip/src/sdp.rs` 定义按 m-line 的 `TransportSpec`（`rtcp_mux`/`rtcp_port`/`mid`/`bundle_group`/`rtcp_fb`/`ssrc`）
- [x] 1.2 `OfferMedia`/`PeerMedia` 保留每条 m-line 的 `TransportSpec`，不再用全局 `rtcp_mux`
- [x] 1.3 生成 answer 时按 m-line 写入 `a=rtcp-mux`、`a=rtcp:<port>`、`a=mid`（mid/mux 已按 m-line；`a=rtcp` 随 Phase A 端口）
- [x] 1.4 解析/generate `a=rtcp-fb`（按 PT）
- [x] 1.5 解析/generate `a=group:BUNDLE` 与 `a=mid`（阶段 F 前 answer 不写 group；`apply_bundle_group` 已备）
- [x] 1.6 增加 SDP fixture：手机默认、桌面 Bundle、真实 1002（PCMU + `a=rtcp` 非 mux）、普通 RTP、mux-no-ICE、混合 m-line、audio-only、port 0
- [x] 1.7 回归：手机默认 offer 的 answer 含 component 2 候选与 `a=rtcp`（Phase A）

## 2. ICE component 2 与双模式

- [x] 2.1 `ipcam-ice/src/sdp.rs::apply_ice_line` 保留 component 2 候选
- [x] 2.2 `media_endpoint` 按 component 取端口（RTP=1，RTCP=2）
- [x] 2.3 `IceAgent` 增加按 component 的 `send_on`/`attach_recv_on`（或等价 API）
- [x] 2.4 `IceState` 按 component 汇总；UI 能区分 RTP/RTCP 是否连通
- [x] 2.5 `call-ui/src/session/types.rs`：`RtpPorts`/`RecvSockets` 增加 RTCP 端口/socket
- [x] 2.6 `bind_recv_sockets` 支持 RTP/RTCP 成对绑定与临时端口回退
- [x] 2.7 `session/ice.rs`：`prepare` 按 `TransportSpec` 选择 `components=1/2`
- [x] 2.8 `LocalIce` 存 RTP/RTCP 端口；`answer_sdp` 注入 component 2 + `a=rtcp`
- [x] 2.9 `ipcam-gst/src/ice_media.rs`：非 mux 建 `nicesrc(2)`/`nicesink(2)`，接 `recv_rtcp_sink`
- [x] 2.10 回归：双 component 环回；component 2 失败不误报整体 Connected

## 3. 接收侧 rtpbin 与音画同步

- [x] 3.1 `rtp_recv` 接入 `rtpbin`；每路 5-tuple 一个 session
- [x] 3.2 mux 流直接进 `recv_rtp_sink`；非 mux RTCP 进 `recv_rtcp_sink`
- [x] 3.3 mux 时请求空 `recv_rtcp_sink` 建立 `sync_src`（接 `fakesink`/空源）
- [x] 3.4 处理空源的 `Got data flow before segment event`（补 segment 或安静源）
- [x] 3.5 开 `ntp-sync=true`，配置 `latency`
- [x] 3.6 `request-pt-map` 返回正确 `media/clock-rate/encoding-name/payload`
- [x] 3.7 视频 caps 补 `clock-rate=90000`
- [x] 3.8 通话视频 tap 改 `sync=true`（或带 PTS 的 UI 调度）
- [ ] 3.9 回归：合成 RTP+SR 断言 `ts-offset`/PTS；无 SR 时降级可见（SR 到达/关键帧已测，ts-offset 断言待补）
- [x] 3.10 H265 接收：普通 RTP 与 ICE 都按 `rtph265depay/h265parse/avdec_h265` 建链，PT 取协商值

## 4. 发送侧 rtpbin + funnel + SR

- [ ] 4.1 `rtp_send` 接入 `rtpbin` send session（已完成 ICE `ice_media` 路径；普通 RTP `rtp_send` 仍直发）
- [x] 4.2 `send_rtp_src_N` + `send_rtcp_src_N` 接通用 `funnel`，再进 `udpsink`/`nicesink`
- [x] 4.3 MUST NOT 用 `rtpfunnel` 合 RTCP；`rtpfunnel` 仅用于 BUNDLE 多路 RTP
- [x] 4.4 收发同 session，PLI/FIR 的 `GstForceKeyUnit` 能到编码器
- [x] 4.5 产生 RTCP SR；对端能收到并用于同步
- [x] 4.6 验证 `funnel` + `nicesink`，以及 `sync=true` 的 pacing
- [x] 4.7 回归：发送 mux → 对端 `rtpbin` 收到 SR；`rtpfunnel` 负例
- [x] 4.8 H265 发送：板端优先 `mpph265enc`，开发机回退 `x265enc`；`rtph265pay` + SR 已测

## 5. RTCP 反馈

- [ ] 5.1 SDP `a=rtcp-fb` 按 PT 协商（至少 `nack pli`/`ccm fir`）
- [x] 5.2 接收 PLI/FIR → 编码器关键帧
- [ ] 5.2b 实现主动 PLI 桥接：补 ssrc/payload 或直接构造 PLI，不能依赖 `rtph264depay request-keyframe` 自动发（接收 PLI 已由 rtpbin 原生送达编码器）
- [ ] 5.3 接收侧丢包 → 主动发 PLI（限速/去重）
- [ ] 5.4 统计：`sent-pli`/`recv-pli`/`sent-fir`/`recv-fir`
- [x] 5.5 已定：NACK/RTX 不在本期；后续单独立项
- [x] 5.6 回归：PLI 触发关键帧；未协商时不发对应反馈

## 6. TURN（后置，不在本期）

TURN 不在本期；后续单独立项：`IceConfig` TURN、libnice relay 候选、coturn 联调。

## 7. 真 BUNDLE（本期做）

- [x] 7.1 单 agent、单 5-tuple，多 m-line 共享
- [x] 7.2 一个 `rtpbin` session 承载多 SSRC/PT；`request-pt-map` 正确
- [x] 7.3 `recv_rtp_src` 按 PT/SSRC 路由到音频/视频
- [x] 7.4 发送侧 `rtpfunnel` 合多路 RTP，再 `funnel` 合 RTCP
- [x] 7.5 answer 写 `a=group:BUNDLE` + `a=mid`
- [x] 7.6 回归：BUNDLE offer/answer；音视频同一 transport

## 8. 验证

- [x] 8.1 `cargo fmt --all -- --check`
- [x] 8.2 `cargo clippy --workspace --all-targets --features sw-decode -- -D warnings`
- [x] 8.3 `cargo test --workspace --features sw-decode`
- [x] 8.4 SDP fixture 全通过
- [x] 8.5 headless：component 2、mux 收/发、SR/PTS、PLI/FIR、BUNDLE
- [x] 8.10 headless：H265 普通 RTP 收/发、ICE H265 收/发、SR
- [ ] 8.6 真机：Android 默认 offer、桌面 Bundle 开/关、PBX recording 开/关、BUNDLE 通话
- [ ] 8.7 真机：RK3566 上 latency/CPU/唇音同步
- [ ] 8.8 更新 `docs/av-sync.md`、`docs/pitfalls.md`、README 已知问题 12/13/14
- [x] 8.9 真机 1002 SIP 普通 RTP：PCMU/H264 + `a=rtcp` 非 mux；recvonly 无本端发送
