//! 传输通道的**唯一**决策点：要不要加密、用哪个 cid、盐和序号从哪来。
//!
//! 为什么必须只有一处：建连循环和 `rebuild_transfers` 是同一件事的两个入口。
//! 各写一份的直接后果是「第一次连接是加密的、取消重连之后变明文」，而两条日志都写着
//! 「已绑定」—— 这种 bug 只在「取消后重连」这条路上出现，最难复现。

use ring::rand::SystemRandom;
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use super::channel::{Csalt, CsaltGenerator};
use super::kdf::DerivedKeys;
use super::stream::DataChannel;
use crate::log;

/// 通道号 = **网卡清单里的下标**。
///
/// 不是 transfers 里的位置：清单里可能有连不上而被跳过的网卡（skip / 超时），
/// 跳过一个之后 transfers 的下标就整体前移，两端对不上 —— 症状是
/// 「某条通道莫名其妙解不开」，而且只在有心跳网卡时出现。
pub fn transfer_cid(all_names: &[String], name: &str) -> Option<u8> {
    all_names.iter().position(|n| n == name).map(|i| i as u8)
}

/// 会话级的盐生成器：去重集合必须跨通道共享，否则「重连后换盐」这条保证就没有了。
fn salts() -> &'static Mutex<CsaltGenerator> {
    static SALTS: OnceLock<Mutex<CsaltGenerator>> = OnceLock::new();
    SALTS.get_or_init(|| Mutex::new(CsaltGenerator::new()))
}

/// 会话内严格递增的 `conn_seq`（从 1 起）。
///
/// 它进 HFXT 报头，也进记录的 AAD；手机侧要求严格大于已见最大值，否则关连接。
fn next_conn_seq() -> u32 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed) as u32
}

/// 地址为空时给个明确占位，别让日志出现 `None`（读日志的人要猜是哪个 None）。
fn describe(addr: Option<std::net::SocketAddr>) -> String {
    match addr {
        Some(addr) => addr.to_string(),
        None => "地址未知".to_string(),
    }
}

/// 决定并构造一条传输通道。
///
/// `keys` 的生命周期是**会话级**（随 `Session` 存活，握手时 clone 一次就够）：
/// 这里只借用 `&DerivedKeys`，不做 clone —— 每条通道再 clone 一次纯属浪费。
///
/// 绑定失败时退回明文而不是关连接：一条通道配不上，其余通道还能传；
/// 但日志必须写明「退回明文」，否则用户看到的只是「这次没加密」。
pub fn open_transfer_channel(
    keys: Option<&DerivedKeys>,
    name: &str,
    cid: u8,
    stream: TcpStream,
) -> DataChannel {
    // 先记下对端地址：日志里必须写清「报头发到哪儿去了」（多网卡时四条记录全靠它区分），
    // 而 `stream` 后面会被 move 进通道。
    let peer = stream.peer_addr().ok();
    let local = stream.local_addr().ok();
    let Some(keys) = keys else {
        // 开关关闭：这条路必须与 3.7.1 逐字节一致（有整条流的基线用例守着）。
        return DataChannel::plain(stream);
    };
    let salt: Csalt = {
        let mut guard = salts().lock().unwrap_or_else(|e| e.into_inner());
        match guard.next_salt(&SystemRandom::new()) {
            Ok(salt) => salt,
            Err(_) => {
                log::warn(
                    "取通道盐失败：这条通道退回明文（随机源坏了，不该发生）",
                );
                return DataChannel::plain(stream);
            }
        }
    };
    let conn_seq = next_conn_seq();
    match DataChannel::bind(
        &stream,
        &keys.prk,
        cid,
        name.as_bytes(),
        salt,
        conn_seq,
        (keys.nprefix_c2s, keys.nprefix_s2c),
    ) {
        Ok(channel) => {
            // 这一行回答三个真机上一定会问的问题：**发出去了没有**（平板只给 ~100ms 的
            // 首字节窗口，报头晚到就是「静默的旧式通道」被拒）、**发往哪个地址**（多网卡时
            // 四条日志里哪条对应哪张网卡）、**用哪个 cid/conn_seq**（手机说「这条通道解不开」
            // 时要能立刻对上是哪条）。
            // 写完之后再补两样东西，都是为了**对账**：真机出现过「电脑说发了 33 字节、
            // 平板 1.5 秒内一个字节都没收到」。要判断是「写错了 socket」还是「对端读错了
            // fd」，日志里必须有本端端口（和平板的 `remote=…:9664` 对齐）和写完那一刻
            // socket 上挂着的错误（RST 会是 10054；`take_error` 把错误取走，不影响后续）。
            let sock_err = stream.take_error().ok().flatten();
            // 再加一刀：写完那一刻**对端有没有把这条连接关掉**。
            // 这是「谁的锅」的分水岭：
            //   * `对端已关闭=false` ⇒ 连接当时还活着，33 字节已经进了内核发送队列，
            //     对端只要在读这条连接就一定能拿到 —— 它读不到，就是它读错了 fd/缓冲；
            //   * `对端已关闭=true` ⇒ 对端在我们写之前/写的同时就关了，这 33 字节去向不明。
            // `probe_closed` 只 peek 不读（非阻塞翻一下再翻回来），不会吃掉任何字节。
            let peer_closed = super::stream::probe_closed(&stream);
            log::info(&format!(
                "已发 HFXT 报头（通道 {}，cid={}，conn_seq={}）本端 {} → 对端 {}，写后 {}，对端已关闭={}",
                name,
                cid,
                conn_seq,
                describe(local),
                describe(peer),
                match sock_err {
                    Some(e) => format!("socket 报错 {:?}", e),
                    None => "无错误".to_string(),
                },
                peer_closed
            ));
            channel
        }
        Err(e) => {
            log::warn(&format!(
                "绑定通道 {}（cid={}）失败，退回明文：{:?}",
                name, cid, e
            ));
            // 报头可能已经写出去了半截，这条 socket 不能再当加密通道用；
            // 但对端会用超时把它丢掉，客户端这边至少不 panic。
            DataChannel::plain(stream)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    /// 通道号必须是**网卡清单里的下标**，不是 transfers 里的位置。
    ///
    /// 场景：清单 3 张网卡，中间那张连不上被跳过；跳过后 transfers 只剩 2 条，
    /// wlan0#2 在 transfers 里的位置是 1 —— 但手机按清单下标认通道，它必须是 2。
    #[test]
    fn cid_is_the_interface_index_not_the_transfer_position() {
        let all = vec![
            "USB_ADB".to_string(),
            "wlan0".to_string(),
            "wlan0#2".to_string(),
        ];
        assert_eq!(transfer_cid(&all, "USB_ADB"), Some(0));
        assert_eq!(
            transfer_cid(&all, "wlan0#2"),
            Some(2),
            "必须是清单下标 2，不是 transfers 位置 1"
        );
        assert_eq!(transfer_cid(&all, "不存在的网卡"), None);
    }

    fn fake_keys() -> DerivedKeys {
        DerivedKeys {
            prk: [3u8; 32],
            master: [4u8; 32],
            c2s: [5u8; 32],
            s2c: [6u8; 32],
            sas_code: "000000".to_string(),
            nprefix_c2s: [7u8; 4],
            nprefix_s2c: [8u8; 4],
        }
    }

    fn pair() -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            // 对端不读，写完就丢；这里只验证「绑没绑上」
            let _ = listener.accept();
            std::thread::sleep(std::time::Duration::from_millis(200));
        });
        TcpStream::connect(addr).unwrap()
    }

    /// 配对开启 ⇒ 通道必须是加密的；关闭 ⇒ 必须与 3.7.1 一样是明文。
    ///
    /// 这条守的是「取消后重连变明文」那个回归点：只要有人把建连或重建其中一处
    /// 改回 `DataChannel::plain`，它就在这里红。
    #[test]
    fn channel_is_secure_only_when_pairing_is_on() {
        let keys = fake_keys();
        let bound = open_transfer_channel(Some(&keys), "wlan0#2", 2, pair());
        assert!(bound.is_secure(), "配对开启时通道必须是加密的");

        let plain = open_transfer_channel(None, "wlan0#2", 2, pair());
        assert!(!plain.is_secure(), "配对关闭时必须保持明文（3.7.1 基线）");
    }
}