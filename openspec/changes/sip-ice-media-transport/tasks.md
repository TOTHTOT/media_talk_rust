## 0. 前置确认与 spike

- [ ] 0.1 确认 Q1：主叫 offer 默认非 mux（component 2），还是 mux
- [ ] 0.2 确认 Q2：NACK/RTX 是否在本期范围
- [ ] 0.3 确认 Q3：真 BUNDLE 是否在本期范围
- [ ] 0.4 确认 Q4：TURN 是否在本期范围
- [ ] 0.5 确认 Q5：发送侧 SR 是否必须（建议必须）
- [ ] 0.6 确认 Q6：客户编解码矩阵（Opus/H264 是否足够）
- [ ] 0.7 spike：`IceAgent(components=2)` + `nicesrc(2)` 收 RTCP、`nicesink(2)` 发 RTCP
- [ ] 0.8 spike：BUNDLE 单 `rtpbin` session 双 PT/SSRC + `request-pt-map`
- [ ] 0.9 spike：主动发 PLI（`rtph264depay request-keyframe` + `rtpbin`）
- [ ] 0.10 spike：`funnel` + `nicesink`（本机已验 `udpsink`）
- [ ] 0.11 板上复核：1.24.13 的 mux 接收、`funnel` 发送、`nicesrc(2)`、PLI/FIR

## 1. TransportSpec 与 SDP

- [ ] 1.1 在 `ipcam-sip/src/sdp.rs` 或新模块定义按 m-line 的 `TransportSpec`（`rtcp_mux`/`rtcp_port`/`mid`/`bundle_group`/`rtcp_fb`/`ssrc`）
- [ ] 1.2 `OfferMedias`/`PeerMedias` 保留每条 m-line 的传输属性，不再用全局 `rtcp_mux`
- [ ] 1.3 生成 answer 时按 m-line 写入 `a=rtcp-mux`、`a=rtcp:<port>`、`a=mid`
- [ ] 1.4 解析/generate `a=rtcp-fb`（按 PT）
- [ ] 1.5 解析/generate `a=group:BUNDLE` 与 `a=mid`（未实现真 BUNDLE 时 answer 不写 group）
- [ ] 1.6 增加 SDP fixture：手机默认、桌面 Bundle、普通 RTP、mux-no-ICE、混合 m-line、audio-only、port 0
- [ ] 1.7 回归：手机默认 offer 的 answer 含 component 2 候选与 `a=rtcp`

## 2. ICE component 2 与双模式

- [ ] 2.1 `ipcam-ice/src/sdp.rs::apply_ice_line` 保留 component 2 候选
- [ ] 2.2 `media_endpoint` 按 component 取端口（RTP=1，RTCP=2）
- [ ] 2.3 `IceAgent` 增加按 component 的 `send_on`/`attach_recv_on`（或等价 API）
- [ ] 2.4 `IceState` 按 component 汇总；UI 能区分 RTP/RTCP 是否连通
- [ ] 2.5 `call-ui/src/session/types.rs`：`RtpPorts`/`RecvSockets` 增加 RTCP 端口/socket
- [ ] 2.6 `bind_recv_sockets` 支持 RTP/RTCP 成对绑定与临时端口回退
- [ ] 2.7 `session/ice.rs`：`prepare` 按 `TransportSpec` 选择 `components=1/2`
- [ ] 2.8 `LocalIce` 存 RTP/RTCP 端口；`answer_sdp` 注入 component 2 + `a=rtcp`
- [ ] 2.9 `ipcam-gst/src/ice_media.rs`：非 mux 建 `nicesrc(2)`/`nicesink(2)`，接 `recv_rtcp_sink`
- [ ] 2.10 回归：双 component 环回；component 2 失败不误报整体 Connected

## 3. 接收侧 rtpbin 与音画同步

- [ ] 3.1 `rtp_recv` 接入 `rtpbin`；每路 5-tuple 一个 session
- [ ] 3.2 mux 流直接进 `recv_rtp_sink`；非 mux RTCP 进 `recv_rtcp_sink`
- [ ] 3.3 mux 时请求空 `recv_rtcp_sink` 建立 `sync_src`（接 `fakesink`/空源）
- [ ] 3.4 处理空源的 `Got data flow before segment event`（补 segment 或安静源）
- [ ] 3.5 开 `ntp-sync=true`，配置 `latency`
- [ ] 3.6 `request-pt-map` 返回正确 `media/clock-rate/encoding-name/payload`
- [ ] 3.7 视频 caps 补 `clock-rate=90000`
- [ ] 3.8 通话视频 tap 改 `sync=true`（或带 PTS 的 UI 调度）
- [ ] 3.9 回归：合成 RTP+SR 断言 `ts-offset`/PTS；无 SR 时降级可见

## 4. 发送侧 rtpbin + funnel + SR

- [ ] 4.1 `rtp_send` 接入 `rtpbin` send session
- [ ] 4.2 `send_rtp_src_N` + `send_rtcp_src_N` 接通用 `funnel`，再进 `udpsink`/`nicesink`
- [ ] 4.3 MUST NOT 用 `rtpfunnel` 合 RTCP；`rtpfunnel` 仅用于 BUNDLE 多路 RTP
- [ ] 4.4 收发同 session，PLI/FIR 的 `GstForceKeyUnit` 能到编码器
- [ ] 4.5 产生 RTCP SR；对端能收到并用于同步
- [ ] 4.6 验证 `funnel` + `nicesink`，以及 `sync=true` 的 pacing
- [ ] 4.7 回归：发送 mux → 对端 `rtpbin` 收到 SR；`rtpfunnel` 负例

## 5. RTCP 反馈

- [ ] 5.1 SDP `a=rtcp-fb` 按 PT 协商（至少 `nack pli`/`ccm fir`）
- [ ] 5.2 接收 PLI/FIR → 编码器关键帧
- [ ] 5.3 接收侧丢包 → 主动发 PLI（限速/去重）
- [ ] 5.4 统计：`sent-pli`/`recv-pli`/`sent-fir`/`recv-fir`
- [ ] 5.5 （若 Q2 做）NACK/RTX：`rtprtxsend`/`rtprtxreceive`/`rtpstorage` + SDP RTX PT
- [ ] 5.6 回归：PLI 触发关键帧；未协商时不发对应反馈

## 6. TURN（若 Q4 做）

- [ ] 6.1 `IceConfig` 增加 TURN URI/凭据（不进日志）
- [ ] 6.2 libnice 生成 relay 候选并写入 SDP
- [ ] 6.3 coturn 联调：对称 NAT 下走 relay
- [ ] 6.4 回归：未配置 TURN 时没有 relay 候选

## 7. 真 BUNDLE（若 Q3 做）

- [ ] 7.1 单 agent、单 5-tuple，多 m-line 共享
- [ ] 7.2 一个 `rtpbin` session 承载多 SSRC/PT；`request-pt-map` 正确
- [ ] 7.3 `recv_rtp_src` 按 PT/SSRC 路由到音频/视频
- [ ] 7.4 发送侧 `rtpfunnel` 合多路 RTP，再 `funnel` 合 RTCP
- [ ] 7.5 answer 写 `a=group:BUNDLE` + `a=mid`
- [ ] 7.6 回归：BUNDLE offer/answer；音视频同一 transport

## 8. 验证

- [ ] 8.1 `cargo fmt --all -- --check`
- [ ] 8.2 `cargo clippy --workspace --all-targets --features sw-decode -- -D warnings`
- [ ] 8.3 `cargo test --workspace --features sw-decode`
- [ ] 8.4 SDP fixture 全通过
- [ ] 8.5 headless：component 2、mux 收/发、SR/PTS、PLI/FIR
- [ ] 8.6 真机：Android 默认 offer、桌面 Bundle 开/关、PBX recording 开/关
- [ ] 8.7 真机：RK3566 上 latency/CPU/唇音同步
- [ ] 8.8 更新 `docs/av-sync.md`、`docs/pitfalls.md`、README 已知问题 12/13/14
