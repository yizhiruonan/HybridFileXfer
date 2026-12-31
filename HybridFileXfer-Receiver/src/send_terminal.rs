//! 发送会话（电脑 → 手机）的只读权威终态事件通道。
//!
//! 这是与 [crate::receive_terminal] 并列、完全独立的 additive 模块：自己的类型、
//! 自己的有界 FIFO、自己的计数器与丢失标记，不共享容量、序号或任何全局状态，
//! 也不承载进度投影、字节数或界面事件。
//!
//! [channel] 创建一个有界 FIFO：发送端 [Publisher] 只保留对共享状态的弱引用，
//! 唯一消费者 [Subscription] 独占共享状态；投递端可以被克隆并显式注入会话，
//! 但不同通道之间没有任何全局状态。
//!
//! 生产者路径和 [Subscription::drain] 都只使用 try_lock，两端都不会等待对方：
//! 缓冲满时生产者不淘汰旧事件，排空端拿不到锁时也只是把队列留给下一次调用。
//! 容量不足、锁争用、计数器耗尽等导致事件没有入队时，通道会在下一次成功的
//! [Subscription::drain] 的 [Batch::loss] 中保守地报告丢失。
//!
//! [Outcome::Verified] 是唯一的正结论：它必须由发送路径在明确观察到「对端 RESULT
//! 报告 ok、携带非空指纹表、且每个指纹都与本端可信的完整指纹匹配」之后显式提交。
//! 写完本端 RESULT、字节发满、进度计数、队列被取走或任何启发式都不能产生它。
//! 未显式提交的回执被析构时只会报告 [Outcome::Unconfirmed]。
//!
//! 每个通道独立从 1 分配 operation，并把调用方传入的 generation 原样写入事件。
//! 模块只使用内存、互斥锁和原子变量；没有文件、网络、定时器或后台线程。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};

/// 一次发送操作（或一次未完成回执的析构）的终态。
///
/// 只有 [Outcome::Verified] 是正结论；[Receipt] 的 Drop 只会报告
/// [Outcome::Unconfirmed]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// 唯一正结论：对端 RESULT 显式 ok，携带非空指纹表，且与本端对本次计划发送的
    /// 全部文件算出的可信指纹逐项一致。不代表其他副作用或界面已更新。
    Verified,
    /// 对端 RESULT 显式报告失败（ok == false）。不据此推断对端半成品文件的清理结果。
    PeerRejected,
    /// 对端声称 ok 并携带非空指纹，但证据与本端可信指纹矛盾（数量 / 大小 / SHA-256
    /// 不一致）。它既不是 Verified，也不是对端显式拒绝。
    VerificationFailed,
    /// 本端未能完成或未能给出完整可信证据：发送线程硬错、无可用传输通道、
    /// 计划发送的文件未全部得到本端指纹等。
    LocalFailure,
    /// 在得到对端终态结论之前被取消或中断：本机停止 / 取消、对端取消、
    /// 控制通道或全部传输通道提前失去。不证明对端已确认或已删除任何数据。
    Interrupted,
    /// 没有观察到结论性的终态证据：对端 ok 但没有指纹、读取 / 等待对端结论失败、
    /// 结论帧残缺或不可用、或回执未经显式提交就被析构。绝不代表成功。
    Unconfirmed,
}

/// 事件类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Started,
    Finished(Outcome),
}

/// 一条按入队顺序排列的事件。
///
/// device 是不透明的完整设备键，不截断、不解析、不归一化；事件里不携带其他载荷。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub generation: u64,
    pub sequence: u64,
    pub operation: u64,
    pub device: String,
    pub kind: Kind,
}

/// 一次非阻塞排空得到的快照。
///
/// loss 为 true 表示自上一次成功排空以来，至少有一次事件投递（包括开始、终态或
/// 未完成回执的析构）因容量不足、争用或计数器耗尽而未入队；该标记随本次成功排空被消费。
/// 若争用恰好发生在排空临界区内，标记会归入本次或下一次成功排空，不会被静默清除。
/// drain 自身因争用拿不到锁时返回 loss == false 的空批次，队列和待报告标记都原样保留。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    pub generation: u64,
    pub loss: bool,
    pub events: Vec<Event>,
}

/// 显式注入发送所在会话的发布端句柄。
///
/// 克隆体共享同一个 FIFO、计数器与丢失标记。所有方法都不会等待接收端。
#[derive(Clone)]
pub struct Publisher {
    shared: Weak<Shared>,
}

/// 发送回执的接收端句柄。
///
/// 不实现 Clone：一个通道只有一个排空者。丢弃它会关闭通道并释放尚未取走的事件；
/// 此后发送端 begin 返回 None，已发出的回执静默失效。
pub struct Subscription {
    shared: Arc<Shared>,
}

/// 已成功入队的开始事件所对应的未完成回执。
///
/// 可以用 [Receipt::finish] 提交唯一一次终态；如果它未经 finish 就被丢弃，
/// 析构函数会尽力补入 Finished(Unconfirmed)，绝不会伪造 Verified。
#[must_use = "尚未提交终态；直接丢弃会按 Unconfirmed 处理"]
pub struct Receipt {
    shared: Weak<Shared>,
    operation: u64,
    device: String,
    finished: bool,
}

struct Shared {
    generation: u64,
    state: Mutex<State>,
    // 争用失败的生产者拿不到 state 锁，必须仍能置位丢失标记。
    loss: AtomicBool,
    // 订阅端已析构。即使某个在途生产者还临时持有 Arc，也不再接受新的开始。
    closed: AtomicBool,
}

struct State {
    capacity: usize,
    queue: VecDeque<Event>,
    // 0 表示已耗尽：不再分配新的序号 / 操作号，绝不回绕到 1。
    next_sequence: u64,
    next_operation: u64,
}

/// 创建一个独立的发送终态有界事件通道。
///
/// capacity 是可同时排队的最大事件数（Started 与 Finished 各占一个槽）；
/// 0 表示禁用投递：所有 begin 返回 None 并置位丢失标记。
/// generation 是调用方提供的标签，原样出现在每个事件和每批结果中。
pub fn channel(generation: u64, capacity: usize) -> (Publisher, Subscription) {
    let shared = Arc::new(Shared {
        generation,
        state: Mutex::new(State {
            capacity,
            // 不按 capacity 预分配：极大的容量值不应在创建通道时就触发巨额分配。
            queue: VecDeque::new(),
            next_sequence: 1,
            next_operation: 1,
        }),
        loss: AtomicBool::new(false),
        closed: AtomicBool::new(false),
    });
    (
        Publisher {
            shared: Arc::downgrade(&shared),
        },
        Subscription { shared },
    )
}

impl Publisher {
    /// 尽力记录一次发送操作的开始。
    ///
    /// 成功时返回回执，且 Started 已进入 FIFO；失败返回 None，不产生事件，
    /// 但会在下一次排空的 loss 中报告这次拒绝。本方法不会等待锁或缓冲空间。
    pub fn begin(&self, device: &str) -> Option<Receipt> {
        let shared = self.shared.upgrade()?;
        if shared.closed.load(Ordering::Acquire) {
            return None;
        }
        let operation = shared.begin(device)?;
        Some(Receipt {
            shared: self.shared.clone(),
            operation,
            // 原样保存完整设备键，供 Finished 事件与 Started 保持一致。
            device: device.to_owned(),
            finished: false,
        })
    }
}

impl Receipt {
    /// The unique positive operation number assigned by this channel when the
    /// receipt was accepted. Read-only; also usable as a per-generation round
    /// identity by additive observers such as send_progress.
    pub fn operation(&self) -> u64 {
        self.operation
    }

    /// 提交终态。
    ///
    /// 调用方必须只在掌握了对应终态的证据后调用；通道本身不验证业务证据。
    /// 终态事件在容量允许且无争用时进入 FIFO；否则被丢弃并置位 loss。
    /// 无论事件是否入队，本回执都已被消费，析构时不会再次补发 Unconfirmed。
    pub fn finish(mut self, outcome: Outcome) {
        self.complete(outcome);
    }

    fn complete(&mut self, outcome: Outcome) {
        if self.finished {
            return;
        }
        // 先置位再投递：即使投递路径异常，Drop 也不会重试并覆盖显式终态。
        self.finished = true;
        let device = std::mem::take(&mut self.device);
        if let Some(shared) = self.shared.upgrade() {
            shared.finish(self.operation, device, outcome);
        }
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        self.complete(Outcome::Unconfirmed);
    }
}

impl Subscription {
    /// 尝试排空当前 FIFO，并把待报告的丢失标记交给本批结果。
    ///
    /// 返回的批次只包含本次调用取走的事件；同一批内按入队顺序排列，
    /// 跨批的 sequence 继续严格递增。没有事件时也会返回带 generation 的空批次。
    /// 若此刻有其他生产者正持有内部锁，本方法立即返回空批次且 loss == false；
    /// 事件仍留在队列中，已置位的丢失标记也不会被消费，下一次成功排空会一并交付。
    /// 方法不等待锁、不睡眠，也不启动后台工作；调用方可在稍后再次调用 drain。
    pub fn drain(&mut self) -> Batch {
        // drain 是唯一消费者，同样不等待锁：WouldBlock 时什么都不改，数据与 loss 都延后。
        let mut state = match self.shared.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => {
                return Batch {
                    generation: self.shared.generation,
                    loss: false,
                    events: Vec::new(),
                };
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                // 生产者持锁时 panic 可能留下不完整的临界区；恢复队列并保守标记丢失。
                self.shared.mark_loss();
                poisoned.into_inner()
            }
        };
        // 与 try_lock 失败的生产者仅通过这个原子变量交互：
        // 在 swap 之前置位的丢失归本批，之后置位的归下一批，二者不会同时漏报。
        let loss = self.shared.loss.swap(false, Ordering::AcqRel);
        let events = state.queue.drain(..).collect();
        Batch {
            generation: self.shared.generation,
            loss,
            events,
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // 先关闭再释放 Arc：与 begin 的检查配对，避免在途 Arc 让已关闭的通道继续接单。
        self.shared.closed.store(true, Ordering::Release);
    }
}

impl Shared {
    fn mark_loss(&self) {
        self.loss.store(true, Ordering::Release);
    }

    /// 生产者永不等待：拿不到锁就立即放弃本次事件，并先留下丢失标记。
    fn try_producer_state(&self) -> Option<MutexGuard<'_, State>> {
        match self.state.try_lock() {
            Ok(state) => Some(state),
            Err(TryLockError::WouldBlock) => {
                self.mark_loss();
                None
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                // 锁中毒说明此前临界区可能不完整，保守标记丢失后继续使用恢复出的状态。
                self.mark_loss();
                Some(poisoned.into_inner())
            }
        }
    }

    fn begin(&self, device: &str) -> Option<u64> {
        let mut state = self.try_producer_state()?;
        // 已关闭的通道没有观察者，不需要也无处报告丢失。
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        if state.queue.len() >= state.capacity
            || state.next_operation == 0
            || state.next_sequence == 0
        {
            self.mark_loss();
            return None;
        }

        let operation = state.next_operation;
        let sequence = state.next_sequence;
        // u64::MAX 仍是合法序号；下一次分配被禁用（记为 0），而不是回绕。
        state.next_operation = operation.checked_add(1).unwrap_or(0);
        state.next_sequence = sequence.checked_add(1).unwrap_or(0);
        state.queue.push_back(Event {
            generation: self.generation,
            sequence,
            operation,
            device: device.to_owned(),
            kind: Kind::Started,
        });
        Some(operation)
    }

    fn finish(&self, operation: u64, device: String, outcome: Outcome) {
        let Some(mut state) = self.try_producer_state() else {
            return;
        };
        if state.queue.len() >= state.capacity || state.next_sequence == 0 {
            self.mark_loss();
            return;
        }

        let sequence = state.next_sequence;
        state.next_sequence = sequence.checked_add(1).unwrap_or(0);
        state.queue.push_back(Event {
            generation: self.generation,
            sequence,
            operation,
            device,
            kind: Kind::Finished(outcome),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Barrier;
    use std::thread;

    fn started(generation: u64, sequence: u64, operation: u64, device: &str) -> Event {
        Event {
            generation,
            sequence,
            operation,
            device: device.to_owned(),
            kind: Kind::Started,
        }
    }

    fn finished(
        generation: u64,
        sequence: u64,
        operation: u64,
        device: &str,
        outcome: Outcome,
    ) -> Event {
        Event {
            generation,
            sequence,
            operation,
            device: device.to_owned(),
            kind: Kind::Finished(outcome),
        }
    }

    #[test]
    fn drain_is_a_snapshot_and_sequences_continue_across_batches() {
        let (publisher, mut subscription) = channel(41, 2);
        assert_eq!(
            subscription.drain(),
            Batch {
                generation: 41,
                loss: false,
                events: Vec::new(),
            }
        );

        let receipt = publisher.begin(" dev ").expect("empty channel accepts");
        assert_eq!(receipt.operation, 1);
        receipt.finish(Outcome::Verified);
        assert_eq!(
            subscription.drain(),
            Batch {
                generation: 41,
                loss: false,
                events: vec![
                    started(41, 1, 1, " dev "),
                    finished(41, 2, 1, " dev ", Outcome::Verified),
                ],
            }
        );
        // 已取走的事件不会在下一批重复出现，也不会凭空报告丢失。
        assert_eq!(
            subscription.drain(),
            Batch {
                generation: 41,
                loss: false,
                events: Vec::new(),
            }
        );

        let second = publisher.begin("second").expect("slots were drained");
        assert_eq!(second.operation, 2);
        drop(second);
        assert_eq!(
            subscription.drain(),
            Batch {
                generation: 41,
                loss: false,
                events: vec![
                    started(41, 3, 2, "second"),
                    finished(41, 4, 2, "second", Outcome::Unconfirmed),
                ],
            }
        );
    }

    #[test]
    fn every_explicit_outcome_and_opaque_device_key_is_preserved() {
        let outcomes = [
            Outcome::Verified,
            Outcome::PeerRejected,
            Outcome::VerificationFailed,
            Outcome::LocalFailure,
            Outcome::Interrupted,
            Outcome::Unconfirmed,
        ];
        let devices = [
            "",
            " phone-A / slot 0 ",
            "设备\tkey\n第二行",
            "\0binary-ish\0",
            "MiXeD-Case/slash:port",
            "device with spaces and / slashes ",
        ];
        let generation = u64::MAX;
        let (publisher, mut subscription) = channel(generation, 12);

        for (index, device) in devices.iter().enumerate() {
            let receipt = publisher.begin(device).expect("capacity fits all events");
            assert_eq!(receipt.operation, index as u64 + 1);
            receipt.finish(outcomes[index]);
        }

        let batch = subscription.drain();
        assert!(!batch.loss);
        assert_eq!(batch.generation, generation);
        let mut expected = Vec::new();
        for (index, device) in devices.iter().enumerate() {
            let operation = index as u64 + 1;
            expected.push(started(generation, operation * 2 - 1, operation, device));
            expected.push(finished(
                generation,
                operation * 2,
                operation,
                device,
                outcomes[index],
            ));
        }
        assert_eq!(batch.events, expected);
        assert!(!subscription.drain().loss);
    }

    #[test]
    fn publisher_clones_share_one_ordered_namespace() {
        let (publisher, mut subscription) = channel(7, 8);
        let clone = publisher.clone();

        let first = publisher.begin("a").expect("first start");
        let second = clone.begin("b").expect("second start");
        // 始态顺序与终态顺序不同，用来证明 FIFO 按入队时刻排列，而不是按 operation 重排。
        second.finish(Outcome::PeerRejected);
        first.finish(Outcome::Verified);

        let batch = subscription.drain();
        assert!(!batch.loss);
        assert_eq!(
            batch.events,
            vec![
                started(7, 1, 1, "a"),
                started(7, 2, 2, "b"),
                finished(7, 3, 2, "b", Outcome::PeerRejected),
                finished(7, 4, 1, "a", Outcome::Verified),
            ]
        );

        // 排空不会把 operation 或 sequence 重置回 1。
        let third = clone.begin("c").expect("third start");
        assert_eq!(third.operation, 3);
        third.finish(Outcome::LocalFailure);
        let next = subscription.drain();
        assert!(!next.loss);
        assert_eq!(
            next.events,
            vec![
                started(7, 5, 3, "c"),
                finished(7, 6, 3, "c", Outcome::LocalFailure),
            ]
        );
    }

    #[test]
    fn independent_channels_and_dropped_subscriptions_are_isolated() {
        let (publisher_a, mut subscription_a) = channel(10, 2);
        let (publisher_b, mut subscription_b) = channel(20, 4);
        let (publisher_c, subscription_c) = channel(30, 4);
        let publisher_c_clone = publisher_c.clone();

        // A 填满并溢出：A 的丢失标记和队列不能污染 B 或 C。
        let a1 = publisher_a.begin("a-1").expect("A slot 1");
        let a2 = publisher_a.begin("a-2").expect("A slot 2");
        assert!(publisher_a.begin("a-overflow").is_none());
        a1.finish(Outcome::Verified);

        let b1 = publisher_b.begin("b-1").expect("B is independent");
        let c1 = publisher_c.begin("c-1").expect("C is independent");
        b1.finish(Outcome::PeerRejected);

        // 丢弃 C 的订阅端：队列连同尚未取走的 Started 一起释放，发送端失效。
        drop(subscription_c);
        c1.finish(Outcome::Verified);
        assert!(publisher_c.begin("c-after-close").is_none());
        assert!(publisher_c_clone.begin("c-clone-after-close").is_none());

        // B 仍然完整、无丢失，且有自己的 generation / operation / sequence。
        let batch_b = subscription_b.drain();
        assert!(!batch_b.loss);
        assert_eq!(
            batch_b,
            Batch {
                generation: 20,
                loss: false,
                events: vec![
                    started(20, 1, 1, "b-1"),
                    finished(20, 2, 1, "b-1", Outcome::PeerRejected),
                ],
            }
        );
        assert!(!subscription_b.drain().loss);

        // A 的两次 Finished 都因满队被拒（显式 Verified 不能覆盖已有事件）。
        let batch_a = subscription_a.drain();
        assert_eq!(
            batch_a,
            Batch {
                generation: 10,
                loss: true,
                events: vec![started(10, 1, 1, "a-1"), started(10, 2, 2, "a-2")],
            }
        );
        assert!(!subscription_a.drain().loss);

        // A 排空后恢复；B 的后续事件仍不受影响。
        let a3 = publisher_a.begin("a-3").expect("A recovered");
        assert_eq!(a3.operation, 3);
        a3.finish(Outcome::Interrupted);
        let recovered_a = subscription_a.drain();
        assert!(!recovered_a.loss);
        assert_eq!(
            recovered_a.events,
            vec![
                started(10, 3, 3, "a-3"),
                finished(10, 4, 3, "a-3", Outcome::Interrupted),
            ]
        );

        let b2 = publisher_b.begin("b-2").expect("B still open");
        assert_eq!(b2.operation, 2);
        b2.finish(Outcome::VerificationFailed);
        let next_b = subscription_b.drain();
        assert!(!next_b.loss);
        assert_eq!(
            next_b.events,
            vec![
                started(20, 3, 2, "b-2"),
                finished(20, 4, 2, "b-2", Outcome::VerificationFailed),
            ]
        );

        // 跨通道存活很久的回执仍绑定原 operation 与原设备键；丢弃时只报 Unconfirmed。
        drop(a2);
        let late_a = subscription_a.drain();
        assert!(!late_a.loss);
        assert_eq!(
            late_a.events,
            vec![finished(10, 5, 2, "a-2", Outcome::Unconfirmed)]
        );
    }

    #[test]
    fn full_queue_drops_explicit_verified_and_recovers_without_false_success() {
        let (publisher, mut subscription) = channel(5, 1);
        let first = publisher.begin("only-slot").expect("empty slot");
        first.finish(Outcome::Verified);

        let overflow = subscription.drain();
        assert!(overflow.loss);
        assert_eq!(overflow.events, vec![started(5, 1, 1, "only-slot")]);
        assert!(overflow
            .events
            .iter()
            .all(|event| !matches!(event.kind, Kind::Finished(Outcome::Verified))));
        assert!(!subscription.drain().loss);

        // 丢弃的终态不占槽，也不消耗下一个 operation 或 sequence。
        let second = publisher.begin("second").expect("slot is free again");
        assert_eq!(second.operation, 2);
        let only_started = subscription.drain();
        assert!(!only_started.loss);
        assert_eq!(only_started.events, vec![started(5, 2, 2, "second")]);
        // Started 已取走，回执仍可把 Finished 放到后面的批次。
        second.finish(Outcome::LocalFailure);
        let only_finished = subscription.drain();
        assert!(!only_finished.loss);
        assert_eq!(
            only_finished.events,
            vec![finished(5, 3, 2, "second", Outcome::LocalFailure)]
        );
    }

    #[test]
    fn zero_capacity_accepts_nothing_and_flags_the_refusal() {
        let (publisher, mut subscription) = channel(9, 0);
        assert!(publisher.begin("device").is_none());
        let refused = subscription.drain();
        assert_eq!(refused.generation, 9);
        assert!(refused.events.is_empty());
        assert!(refused.loss);
        // 丢失标记只报告一次；没有新拒绝时恢复为 false。
        assert!(!subscription.drain().loss);
    }

    #[test]
    fn closed_subscription_refuses_starts_even_while_an_in_flight_arc_exists() {
        let (publisher, subscription) = channel(16, 4);
        // 模拟另一个生产者仍临时持有 Arc 的窗口：不加 closed 标志时弱引用仍能升级。
        let in_flight = Arc::clone(&subscription.shared);
        drop(subscription);
        assert_eq!(Arc::strong_count(&in_flight), 1);
        assert!(publisher.begin("after-close").is_none());
        // 关闭后的拒绝没有观察者，也不应残留无人消费的丢失标记。
        assert!(!in_flight.loss.load(Ordering::Acquire));
        drop(in_flight);
        assert!(publisher.begin("after-release").is_none());
    }

    #[test]
    fn unfinished_receipt_drop_reports_only_unconfirmed() {
        let (publisher, mut subscription) = channel(3, 4);
        let receipt = publisher.begin("dropped").expect("empty channel");
        drop(receipt);
        let batch = subscription.drain();
        assert!(!batch.loss);
        assert_eq!(
            batch.events,
            vec![
                started(3, 1, 1, "dropped"),
                finished(3, 2, 1, "dropped", Outcome::Unconfirmed),
            ]
        );
        assert!(batch
            .events
            .iter()
            .all(|event| event.kind != Kind::Finished(Outcome::Verified)));
    }

    #[test]
    fn dropped_receipt_respects_capacity_and_flags_loss_when_unconfirmed_cannot_fit() {
        let (publisher, mut subscription) = channel(8, 1);
        let receipt = publisher.begin("no-room-for-finish").expect("single slot");
        drop(receipt);
        let batch = subscription.drain();
        assert!(batch.loss);
        // 不淘汰 Started，也不越过容量；丢失必须由 loss 明示。
        assert_eq!(batch.events, vec![started(8, 1, 1, "no-room-for-finish")]);
        assert!(!subscription.drain().loss);
    }

    #[test]
    fn begin_contention_is_nonblocking_and_reported_as_loss() {
        let (publisher, mut subscription) = channel(11, 4);
        {
            // 同线程持有内部锁，确定性地模拟另一个线程正处于临界区。
            let _held = subscription.shared.state.lock().unwrap();
            assert!(publisher.begin("blocked-begin").is_none());
        }

        let batch = subscription.drain();
        assert_eq!(batch.generation, 11);
        assert!(batch.loss);
        assert!(batch.events.is_empty());
        assert!(!subscription.drain().loss);
    }

    #[test]
    fn contended_drain_defers_events_and_pending_loss_without_consuming_them() {
        let (publisher, mut subscription) = channel(17, 4);
        let first = publisher.begin("first").expect("slot 1");
        first.finish(Outcome::Verified);
        let second = publisher.begin("second").expect("slot 3");
        second.finish(Outcome::LocalFailure);
        // 四个槽已满；下一次 begin 被拒并置位 loss，等待下一次成功排空报告。
        assert!(publisher.begin("overflow").is_none());

        // 用独立的 Arc 持锁，确定性地让排空端走到 try_lock 的 WouldBlock 分支。
        let shared = Arc::clone(&subscription.shared);
        let held = shared.state.lock().unwrap();
        let deferred = subscription.drain();
        assert_eq!(
            deferred,
            Batch {
                generation: 17,
                loss: false,
                events: Vec::new(),
            }
        );
        assert!(
            shared.loss.load(Ordering::Acquire),
            "contended drain must not consume a pending loss flag"
        );
        drop(held);

        // 锁释放后，数据与待报告的 loss 一并延后交付，且顺序与序号完全不变。
        let delivered = subscription.drain();
        assert!(delivered.loss);
        assert_eq!(
            delivered.events,
            vec![
                started(17, 1, 1, "first"),
                finished(17, 2, 1, "first", Outcome::Verified),
                started(17, 3, 2, "second"),
                finished(17, 4, 2, "second", Outcome::LocalFailure),
            ]
        );
        assert_eq!(
            subscription.drain(),
            Batch {
                generation: 17,
                loss: false,
                events: Vec::new(),
            }
        );
    }

    #[test]
    fn finish_and_drop_contention_are_reported_and_never_fabricate_verification() {
        let (publisher, mut subscription) = channel(12, 4);

        let first = publisher.begin("r1").expect("r1 starts");
        {
            let _held = subscription.shared.state.lock().unwrap();
            first.finish(Outcome::Verified);
        }
        let missing_finish = subscription.drain();
        assert!(missing_finish.loss);
        assert_eq!(missing_finish.events, vec![started(12, 1, 1, "r1")]);
        assert!(missing_finish
            .events
            .iter()
            .all(|event| !matches!(event.kind, Kind::Finished(Outcome::Verified))));
        assert!(!subscription.drain().loss);

        let second = publisher.begin("r2").expect("r2 starts");
        {
            let _held = subscription.shared.state.lock().unwrap();
            drop(second);
        }
        let missing_drop = subscription.drain();
        assert!(missing_drop.loss);
        assert_eq!(missing_drop.events, vec![started(12, 2, 2, "r2")]);
        assert!(missing_drop
            .events
            .iter()
            .all(|event| !matches!(event.kind, Kind::Finished(_))));
        assert!(!subscription.drain().loss);

        // 争用结束后，同一个通道仍可为后续回执正常记录 Unconfirmed。
        let third = publisher.begin("r3").expect("r3 starts");
        assert_eq!(third.operation, 3);
        drop(third);
        let delivered_drop = subscription.drain();
        assert!(!delivered_drop.loss);
        assert_eq!(
            delivered_drop.events,
            vec![
                started(12, 3, 3, "r3"),
                finished(12, 4, 3, "r3", Outcome::Unconfirmed),
            ]
        );
    }

    #[test]
    fn operation_and_sequence_counters_fail_closed_at_u64_max() {
        // 所有 u64 操作号用尽：最大号本身仍有效，下一次 begin 被拒并报丢失。
        let (publisher, mut subscription) = channel(14, 8);
        subscription.shared.state.lock().unwrap().next_operation = u64::MAX;
        let last_operation = publisher.begin("last-op").expect("u64::MAX is valid");
        assert_eq!(last_operation.operation, u64::MAX);
        last_operation.finish(Outcome::Verified);
        assert!(publisher.begin("operation-overflow").is_none());
        let batch = subscription.drain();
        assert!(batch.loss);
        assert_eq!(
            batch.events,
            vec![
                started(14, 1, u64::MAX, "last-op"),
                finished(14, 2, u64::MAX, "last-op", Outcome::Verified),
            ]
        );
        assert!(!subscription.drain().loss);

        // 所有 u64 事件序号用尽：最后一个 Started 可入队，后续终态与新开始全部 fail-closed。
        let (publisher, mut subscription) = channel(15, 8);
        subscription.shared.state.lock().unwrap().next_sequence = u64::MAX;
        let last_sequence = publisher.begin("last-seq").expect("u64::MAX is valid");
        assert_eq!(last_sequence.operation, 1);
        last_sequence.finish(Outcome::Verified);
        let batch = subscription.drain();
        assert!(batch.loss);
        assert_eq!(batch.events, vec![started(15, u64::MAX, 1, "last-seq")]);
        assert!(!subscription.drain().loss);
        assert!(publisher.begin("sequence-overflow").is_none());
        let refused = subscription.drain();
        assert!(refused.loss);
        assert!(refused.events.is_empty());
        assert!(!subscription.drain().loss);
    }

    #[test]
    fn handles_have_expected_thread_safety() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Publisher>();
        assert_send_sync::<Subscription>();
        assert_send_sync::<Receipt>();
        assert_send_sync::<Batch>();
        assert_send_sync::<Event>();
    }

    #[test]
    fn send_and_receive_channels_share_no_capacity_sequence_or_loss_state() {
        // 同一个 generation 标签、同样的设备键、同样的容量数字都不是共享状态。
        let (receive_publisher, mut receive_subscription) = crate::receive_terminal::channel(55, 1);
        let (send_publisher, mut send_subscription) = channel(55, 4);

        let _receive_receipt = receive_publisher.begin("shared-key").expect("receive slot");
        let send_first = send_publisher.begin("shared-key").expect("send slot 1");
        // 两个通道各自从 1 开始编号，互不占用对方的 operation / sequence。
        send_first.finish(Outcome::Verified);

        // 接收通道容量 1 塞满并溢出 → 只置位接收通道的 loss。
        assert!(receive_publisher.begin("receive-overflow").is_none());
        // 发送通道仍有自己的 4 个槽，不因接收通道满 / loss 而拒绝。
        let send_second = send_publisher
            .begin("shared-key")
            .expect("receive overflow must not consume send capacity");
        send_second.finish(Outcome::PeerRejected);

        let receive_batch = receive_subscription.drain();
        assert!(receive_batch.loss);
        assert_eq!(receive_batch.events.len(), 1);
        assert_eq!(receive_batch.events[0].sequence, 1);
        assert_eq!(receive_batch.events[0].operation, 1);

        let send_batch = send_subscription.drain();
        assert!(!send_batch.loss, "receive loss must not leak into send");
        assert_eq!(send_batch.generation, 55);
        assert_eq!(
            send_batch.events,
            vec![
                started(55, 1, 1, "shared-key"),
                finished(55, 2, 1, "shared-key", Outcome::Verified),
                started(55, 3, 2, "shared-key"),
                finished(55, 4, 2, "shared-key", Outcome::PeerRejected),
            ]
        );
        // 接收方向的事件仍是它自己的类型与序号，没有被发送事件混入。
        assert!(receive_batch
            .events
            .iter()
            .all(|event| event.kind == crate::receive_terminal::Kind::Started));
        // 发送通道排空后没有遗留丢失标记。
        assert!(!send_subscription.drain().loss);
    }

    #[test]
    fn concurrent_producers_and_drainer_preserve_order_and_report_every_gap() {
        const GENERATION: u64 = 77;
        const PRODUCERS: usize = 4;
        const PER_PRODUCER: usize = 200;
        const CAPACITY: usize = 24;

        fn expected_outcome(index: usize) -> Outcome {
            match index % 6 {
                0 => Outcome::Verified,
                1 => Outcome::LocalFailure,
                2 => Outcome::PeerRejected,
                3 => Outcome::Interrupted,
                4 => Outcome::VerificationFailed,
                _ => Outcome::Unconfirmed,
            }
        }

        let (publisher, mut subscription) = channel(GENERATION, CAPACITY);
        let remaining = Arc::new(AtomicUsize::new(PRODUCERS));
        let accepted = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(PRODUCERS + 1));
        let mut handles = Vec::new();

        for worker in 0..PRODUCERS {
            let publisher = publisher.clone();
            let remaining = Arc::clone(&remaining);
            let accepted = Arc::clone(&accepted);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                let mut local_accepted = 0usize;
                for index in 0..PER_PRODUCER {
                    let device = format!("device-{worker}-{index}");
                    let Some(receipt) = publisher.begin(&device) else {
                        // 容量不足或 try_lock 争用：begin 返回 None，通道已负责置位 loss。
                        thread::yield_now();
                        continue;
                    };
                    local_accepted += 1;
                    match index % 6 {
                        0 => receipt.finish(Outcome::Verified),
                        1 => receipt.finish(Outcome::LocalFailure),
                        2 => receipt.finish(Outcome::PeerRejected),
                        3 => receipt.finish(Outcome::Interrupted),
                        4 => receipt.finish(Outcome::VerificationFailed),
                        // 未完成回执被丢弃，测试其析构路径会在并发下报告 Unconfirmed。
                        _ => drop(receipt),
                    }
                }
                accepted.fetch_add(local_accepted, AtomicOrdering::Release);
                remaining.fetch_sub(1, AtomicOrdering::Release);
            }));
        }

        barrier.wait();
        let mut batches = Vec::new();
        while remaining.load(AtomicOrdering::Acquire) != 0 {
            batches.push(subscription.drain());
            thread::yield_now();
        }
        for handle in handles {
            handle.join().expect("producer thread must not panic");
        }
        // 最后一个生产者退出后，把队列与可能刚置位的争用丢失标记全部收走。
        batches.push(subscription.drain());

        let accepted_total = accepted.load(AtomicOrdering::Acquire);
        assert!(accepted_total > 0, "at least one start should be accepted");
        assert!(batches.iter().all(|batch| batch.generation == GENERATION));
        let saw_loss = batches.iter().any(|batch| batch.loss);

        let mut next_sequence = 1u64;
        let mut next_operation = 1u64;
        let mut open: HashMap<u64, (String, Outcome)> = HashMap::new();
        let mut finished_ops: HashSet<u64> = HashSet::new();

        for batch in &batches {
            for event in &batch.events {
                assert_eq!(event.generation, GENERATION);
                // 单消费者按 drain 调用顺序检查：跨批也必须连续、严格递增。
                assert_eq!(event.sequence, next_sequence, "sequence gap or reorder");
                next_sequence += 1;
                match event.kind {
                    Kind::Started => {
                        assert_eq!(event.operation, next_operation, "start order");
                        next_operation += 1;
                        let suffix = event
                            .device
                            .rsplit('-')
                            .next()
                            .expect("device has suffix")
                            .parse::<usize>()
                            .expect("device suffix is the attempted index");
                        let previous = open.insert(
                            event.operation,
                            (event.device.clone(), expected_outcome(suffix)),
                        );
                        assert!(previous.is_none(), "operation started twice");
                    }
                    Kind::Finished(outcome) => {
                        let (started_device, expected) = open
                            .get(&event.operation)
                            .expect("finish must follow its own start in FIFO order");
                        assert_eq!(&event.device, started_device);
                        assert_eq!(outcome, *expected, "terminal outcome changed");
                        assert!(
                            finished_ops.insert(event.operation),
                            "operation finished more than once"
                        );
                    }
                }
            }
        }

        // 每个被接受的 Started 都不得静默消失，也不得重复或乱序。
        assert_eq!(open.len(), accepted_total);
        assert_eq!(next_operation as usize, accepted_total + 1);
        // 每个被接受回执都尝试过且只尝试过一次终态；缺失的终态必须有 loss 覆盖。
        assert!(finished_ops.len() <= accepted_total);
        assert!(!finished_ops.is_empty());
        if finished_ops.len() < accepted_total {
            assert!(
                saw_loss,
                "{} accepted receipts but only {} finished, without any loss flag",
                accepted_total,
                finished_ops.len()
            );
        }
        // 只有显式 finish(Verified) 的索引才允许出现正结论；Drop 的索引永不升级。
        for batch in &batches {
            for event in &batch.events {
                if let Kind::Finished(Outcome::Verified) = event.kind {
                    let suffix = event
                        .device
                        .rsplit('-')
                        .next()
                        .and_then(|s| s.parse::<usize>().ok())
                        .expect("verified event keeps its device key");
                    assert_eq!(
                        suffix % 6,
                        0,
                        "only explicit evidence commit may be Verified"
                    );
                }
            }
        }
    }
}
