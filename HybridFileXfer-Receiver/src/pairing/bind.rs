//! HFXT 绑定报头：一条传输通道上**唯一明文**的 33 字节。
//!
//! 布局（文档 §5.5）：
//!
//! ```text
//! 偏移  长度  字段
//!  0     4    魔术 "HFXT"（48 46 58 54）
//!  4     1    cid        通道号 = 网卡清单下标，0..=254；0xFF 保留给控制通道
//!  5     8    kcommit    HKDF-Expand(prk, "hfx-cid" ‖ cid ‖ u16be name_len ‖ name, 8)
//! 13    16    csalt       每条连接新抽的系统随机盐，会话内不重复
//! 29     4    conn_seq    会话内严格递增（u32 大端，从 1 起）
//! ```
//!
//! **为什么这段是明文**：手机必须先知道 "这条连接属于哪条通道、用什么盐"才能配出记录层密钥，
//! 而配密钥这件事不能建立在已加密的通道上（先有鸡还是先有蛋）。所以这段不加密，
//! 但它**在密码学上不是裸的**：cid 进 AAD、conn_seq 进 AAD、csalt 参与密钥派生 ——
//! 改任何一个都会让后续记录解不开。魔术和长度是结构校验。
//!
//! **手机端不回任何应答**：认领成功的唯一表现是 "电脑下一条记录能被我解开"。
//! 一旦有应答，端口扫描就能靠它区分 "通道名猜对了" 和 "猜错了"。

use super::channel::Csalt;
use super::kdf;
use super::{PairError, PairResult};

/// 魔术四个字节。
pub const MAGIC: [u8; 4] = *b"HFXT";
/// 报头总长。手机侧读缓冲必须 ≥ 这个数（`ServerListener.java:77` 现在只有 4）。
pub const BIND_LEN: usize = 33;
/// 控制通道的 cid，传输通道**永远不许**用这个值（它没有 HFXT 报头）。
pub const CONTROL_CID: u8 = 0xFF;

/// 一条传输通道连接的绑定报头。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BindHeader {
    pub cid: u8,
    pub kcommit: [u8; 8],
    pub csalt: Csalt,
    pub conn_seq: u32,
}

impl BindHeader {
    /// 电脑侧构造：`kcommit` 由握手时的 prk 派生，`csalt`/`conn_seq` 由调用方给。
    ///
    /// `csalt` 不做默认值：写成可选参数就一定有人忘传，然后就回到 nonce 复用（IS-5）。
    pub fn new(
        prk: &[u8],
        cid: u8,
        name: &[u8],
        csalt: Csalt,
        conn_seq: u32,
    ) -> PairResult<BindHeader> {
        if cid == CONTROL_CID || conn_seq == 0 {
            return Err(PairError::BadRecord);
        }
        Ok(BindHeader { cid, kcommit: kdf::kcommit(prk, cid, name)?, csalt, conn_seq })
    }

    /// 拼成线上字节（大端，字段顺序见模块头）。
    pub fn encode(&self) -> [u8; BIND_LEN] {
        let mut out = [0u8; BIND_LEN];
        out[..4].copy_from_slice(&MAGIC);
        out[4] = self.cid;
        out[5..13].copy_from_slice(&self.kcommit);
        out[13..29].copy_from_slice(&self.csalt);
        out[29..33].copy_from_slice(&self.conn_seq.to_be_bytes());
        out
    }

    /// 手机侧解析。**所有拒绝都只返回错误，不回任何帧**（不给扫描器 oracle）。
    pub fn decode(frame: &[u8]) -> PairResult<BindHeader> {
        if frame.len() != BIND_LEN {
            return Err(PairError::BadRecord);
        }
        if frame[..4] != MAGIC {
            return Err(PairError::BadRecord);
        }
        let cid = frame[4];
        if cid == CONTROL_CID {
            // 控制通道没有 HFXT 报头；出现 0xFF 只可能是实现错或有人拼包。
            return Err(PairError::BadRecord);
        }
        let conn_seq = u32::from_be_bytes([frame[29], frame[30], frame[31], frame[32]]);
        if conn_seq == 0 {
            return Err(PairError::BadRecord);
        }
        let mut kcommit = [0u8; 8];
        kcommit.copy_from_slice(&frame[5..13]);
        let mut csalt = [0u8; 16];
        csalt.copy_from_slice(&frame[13..29]);
        Ok(BindHeader { cid, kcommit, csalt, conn_seq })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::testutil::hex;

    /// 附录 A.4 的 prk、A.5 的 kcommit。
    fn kat_prk() -> Vec<u8> {
        hex("662d1268227dd416468ee6c24d5fc75871e7d9599a234a501b85cd737bdde09c")
    }

    fn kat_salt() -> Csalt {
        let mut salt = [0u8; 16];
        for (i, b) in salt.iter_mut().enumerate() {
            *b = 0xa0 + i as u8;
        }
        salt
    }

    fn kat_header() -> BindHeader {
        BindHeader::new(&kat_prk(), 5, b"wlan0#2", kat_salt(), 1).unwrap()
    }

    /// 33 字节必须逐字节等于约定（手机端照这个实现，差一个字节就永远连不上）。
    #[test]
    fn hfxt_bytes_match_the_spec() {
        let frame = kat_header().encode();
        assert_eq!(&frame[..4], b"HFXT", "魔术必须是 ASCII HFXT");
        assert_eq!(frame.len(), BIND_LEN);
        let hexed = {
            let mut s = String::new();
            for b in frame.iter() {
                s.push_str(&format!("{:02x}", b));
            }
            s
        };
        assert_eq!(
            hexed,
            "4846585405".to_string() + "97fef8c0297d8e72" + "a0a1a2a3a4a5a6a7a8a9aaabacadaeaf" + "00000001",
            "HFXT 报头字节与约定不一致"
        );
    }

    /// 编解码往返：解析结果必须与原文相等（含 cid/csalt/conn_seq）。
    #[test]
    fn encode_decode_round_trip() {
        let header = kat_header();
        let decoded = BindHeader::decode(&header.encode()).unwrap();
        assert_eq!(decoded, header);
    }

    /// 该拒的都得拒：魔术错、cid=0xFF、conn_seq=0、长度不对。
    #[test]
    fn malformed_headers_are_rejected() {
        let good = kat_header().encode();

        let mut bad_magic = good;
        bad_magic[0] = b'X';
        assert!(BindHeader::decode(&bad_magic).is_err(), "魔术错必须拒");

        let mut bad_cid = good;
        bad_cid[4] = CONTROL_CID;
        assert!(BindHeader::decode(&bad_cid).is_err(), "cid=0xFF 必须拒");

        let mut bad_seq = good;
        bad_seq[29..33].copy_from_slice(&0u32.to_be_bytes());
        assert!(BindHeader::decode(&bad_seq).is_err(), "conn_seq=0 必须拒");

        assert!(BindHeader::decode(&good[..32]).is_err(), "短包必须拒");
        assert!(BindHeader::decode(&good[..]).is_ok(), "原包必须能解");
    }

    /// 构造侧也不许产出一个 0xFF 的 cid 或 0 序号（不能指望对面替我拦）。
    #[test]
    fn construction_rejects_reserved_values() {
        assert!(BindHeader::new(&kat_prk(), CONTROL_CID, b"wlan0", kat_salt(), 1).is_err());
        assert!(BindHeader::new(&kat_prk(), 0, b"wlan0", kat_salt(), 0).is_err());
    }
}