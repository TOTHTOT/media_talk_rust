//! ICE blob: libnice 原生 SDP 文本的薄包装.
//!
//! blob 在对端之间原样搬运 (WS JSON 或剪贴板), 进出库走
//! `nice_agent_generate_local_sdp` / `nice_agent_parse_remote_sdp`,
//! 本模块只做候选行解析供 UI 状态展示.

use std::net::IpAddr;

/// 对端搬运的 ICE 信令单元 (libnice SDP 文本).
#[derive(Debug, Clone)]
pub struct IceBlob(String);

impl IceBlob {
    pub(crate) fn new_unchecked(sdp: String) -> Self {
        Self(sdp)
    }

    /// 从对端搬运来的 SDP 文本构造 (WS payload / 手动导入路径).
    /// 不做解析校验 — 合法性在对端 blob 经 [`crate::IceAgent::add_remote`]
    /// 喂入时被 libnice 检查. `new_unchecked` 的公开版, 供 call-ui 等
    /// crate 的消费侧使用 (库内生产路径仍走 `new_unchecked`).
    pub fn from_sdp(sdp: String) -> Self {
        Self(sdp)
    }

    /// 原始 SDP 文本 (WS/剪贴板搬运载体).
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 日志友好副本: CRLF 归一为 LF 并去掉尾部空行 (SDP 原文是 CRLF,
    /// 直接打进终端日志会带多余 \r). 仅用于展示, 信令搬运仍走 [`as_str`].
    pub fn pretty(&self) -> String {
        self.0.replace("\r\n", "\n").trim_end().to_string()
    }

    /// 解析 `a=candidate:` 行 (RFC 5245 语法) 供状态展示; 坏行跳过不 panic.
    pub fn candidates(&self) -> Vec<CandidateLine> {
        self.0
            .lines()
            .filter_map(|line| CandidateLine::parse(line.trim()).ok())
            .collect()
    }

    /// 只保留指定 component 的候选行, 其余行原样保留.
    ///
    /// 对端即使声明 rtcp-mux, 也可能继续收集 component 2 候选; 本端
    /// 单 component 的 agent 喂入这种 SDP 会被 libnice 整体拒绝. 过滤
    /// 掉本地不会使用的 component 2 候选, 保留 ufrag/pwd 和媒体行.
    pub fn retain_candidate_component(&self, component: u32) -> Self {
        let mut out = String::with_capacity(self.0.len());
        for raw in self.0.lines() {
            let line = raw.trim_end_matches('\r');
            if let Some(rest) = line.trim().strip_prefix("a=candidate:")
                && rest
                    .split_whitespace()
                    .nth(1)
                    .and_then(|part| part.parse::<u32>().ok())
                    .is_some_and(|candidate| candidate != component)
            {
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        Self(out)
    }

    /// 只保留指定本机接口的候选 (host 地址或 srflx 的 raddr).
    ///
    /// libnice 0.1.17+ 会为每个 host 候选分配不同端口; 如果把所有网卡
    /// 都写进 SDP, 对端会看到同一 component 的端口不断递增. SIP 的
    /// `c=`/`m=` 已经选定了一个本机地址, 其余接口既不可达也不需要,
    /// 这里按该地址裁剪, 让 host/srflx 都落在 m= 端口上.
    pub fn retain_local_interface(&self, local_ip: IpAddr) -> Self {
        let mut out = String::with_capacity(self.0.len());
        for raw in self.0.lines() {
            let line = raw.trim_end_matches('\r');
            if let Some(rest) = line.trim().strip_prefix("a=candidate:") {
                let fields: Vec<&str> = rest.split_whitespace().collect();
                let kind = fields.get(7).copied().unwrap_or_default();
                let keep = match kind {
                    "host" => fields
                        .get(4)
                        .and_then(|addr| addr.parse::<IpAddr>().ok())
                        .is_some_and(|addr| addr == local_ip),
                    "srflx" => candidate_raddr(rest) == Some(local_ip),
                    // 本端不配置 TURN, relay 候选不会出现; 出现了也不该
                    // 绕过 c= 选定的接口.
                    _ => false,
                };
                if !keep {
                    continue;
                }
            }
            out.push_str(line);
            out.push('\n');
        }
        Self(out)
    }
}

/// 取候选行里 `raddr` 后的地址 (srflx 的本地基地址).
fn candidate_raddr(rest: &str) -> Option<IpAddr> {
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let index = fields.iter().position(|field| *field == "raddr")?;
    fields.get(index + 1)?.parse().ok()
}

/// 一条解析后的候选 (仅展示用, 不参与 ICE 逻辑).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateLine {
    pub foundation: String,
    pub component: u32,
    pub priority: u32,
    pub address: IpAddr,
    pub port: u16,
    pub kind: CandKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandKind {
    Host,
    Srflx,
    Relay,
}

impl CandidateLine {
    /// 解析单行 `a=candidate:foundation component transport priority ip port typ kind`.
    ///
    /// # Arguments
    ///
    /// * `line`: SDP 属性行, 可带 `a=` 前缀.
    ///
    /// returns: Result<CandidateLine, BlobError>
    ///
    /// # Examples
    ///
    /// ```
    ///
    /// ```
    fn parse(line: &str) -> Result<Self, BlobError> {
        let line = line.strip_prefix("a=candidate:").unwrap_or(line);
        let f: Vec<&str> = line.split_whitespace().collect();
        // 最小字段: foundation comp transport priority addr port typ kind
        if f.len() < 8 {
            return Err(BlobError::BadCandidateLine(line.into()));
        }
        let parse_kind = |s: &str| match s {
            "host" => Ok(CandKind::Host),
            "srflx" => Ok(CandKind::Srflx),
            "relay" => Ok(CandKind::Relay),
            other => Err(BlobError::BadCandidateLine(format!("typ {other}"))),
        };
        Ok(Self {
            foundation: f[0].into(),
            component: f[1]
                .parse()
                .map_err(|_| BlobError::BadCandidateLine(line.into()))?,
            priority: f[3]
                .parse()
                .map_err(|_| BlobError::BadCandidateLine(line.into()))?,
            address: f[4]
                .parse()
                .map_err(|_| BlobError::BadCandidateLine(line.into()))?,
            port: f[5]
                .parse()
                .map_err(|_| BlobError::BadCandidateLine(line.into()))?,
            kind: parse_kind(f[7])?,
        })
    }
}

/// blob 文本解析错误 (展示路径, 非 ICE 控制路径).
#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    #[error("bad candidate line: {0}")]
    BadCandidateLine(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "v=0\r\n\
        m=video 1 RTP/AVP 96\r\n\
        a=ice-ufrag:abcd\r\n\
        a=ice-pwd:efghEFGHefghEFGHefgh\r\n\
        a=candidate:1 1 UDP 2013266431 192.168.1.5 51234 typ host\r\n\
        a=candidate:2 1 UDP 2013266430 118.31.0.10 37891 typ srflx raddr 192.168.1.5 rport 51234\r\n";

    #[test]
    fn parses_candidate_lines() {
        let blob = IceBlob::new_unchecked(SAMPLE.into());
        let cands = blob.candidates();
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].kind, CandKind::Host);
        assert_eq!(cands[0].address, "192.168.1.5".parse::<IpAddr>().unwrap());
        assert_eq!(cands[0].port, 51234);
        assert_eq!(cands[1].kind, CandKind::Srflx);
        assert_eq!(cands[1].foundation, "2");
    }

    #[test]
    fn ignores_unrelated_lines() {
        let blob = IceBlob::new_unchecked("v=0\r\na=ice-pwd:x\r\n".into());
        assert!(blob.candidates().is_empty());
    }

    #[test]
    fn skips_malformed_candidate_line() {
        // 缺 port 的行不产生条目也不 panic.
        let blob = IceBlob::new_unchecked("a=candidate:1 1 UDP 100 10.0.0.1 typ host\r\n".into());
        assert!(blob.candidates().is_empty());
    }

    /// 只留指定 component, 且重写后的 blob 必须是 LF.
    /// CRLF 会让 libnice 的 parse_remote_sdp 把整份 SDP 判失败.
    #[test]
    fn retain_candidate_component_keeps_one_and_uses_lf() {
        let blob = IceBlob::new_unchecked(
            "m=- 5000 ICE/SDP\r\n\
             a=ice-ufrag:abcd\r\n\
             a=ice-pwd:efghEFGHefghEFGHefgh\r\n\
             a=candidate:1 1 UDP 100 192.168.1.5 5000 typ host\r\n\
             a=candidate:1 2 UDP 99 192.168.1.5 5001 typ host\r\n"
                .into(),
        );
        let filtered = blob.retain_candidate_component(1);
        assert!(!filtered.as_str().contains('\r'), "blob must stay LF");
        let cands = filtered.candidates();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].component, 1);
    }

    /// 只保留 c= 选定的本机接口, 避免 libnice 为其它网卡生成递增端口.
    #[test]
    fn retain_local_interface_keeps_host_and_matching_srflx() {
        let blob = IceBlob::new_unchecked(
            "m=- 51234 ICE/SDP\n\
             a=ice-ufrag:abcd\n\
             a=ice-pwd:efghEFGHefghEFGHefgh\n\
             a=candidate:1 1 UDP 100 192.168.1.5 51234 typ host\n\
             a=candidate:2 1 UDP 99 10.0.0.9 52000 typ host\n\
             a=candidate:3 1 UDP 90 118.31.0.10 37891 typ srflx raddr 192.168.1.5 rport 51234\n\
             a=candidate:4 1 UDP 80 118.31.0.11 37892 typ srflx raddr 10.0.0.9 rport 52000\n"
                .into(),
        );
        let filtered = blob.retain_local_interface("192.168.1.5".parse().unwrap());
        let cands = filtered.candidates();
        assert_eq!(cands.len(), 2, "one host + one matching srflx");
        let host = cands.iter().find(|c| c.kind == CandKind::Host).unwrap();
        assert_eq!(host.port, 51234);
        assert_eq!(host.address, "192.168.1.5".parse::<IpAddr>().unwrap());
        assert!(
            cands.iter().any(|c| c.kind == CandKind::Srflx),
            "srflx for the selected interface must stay"
        );
    }
}
