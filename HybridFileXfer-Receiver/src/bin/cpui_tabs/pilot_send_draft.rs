//! Pure pilot staging and explicit confirm guard for Explorer-delivered files.
//!
//! This is the read-only predecessor of a future Explorer send hook. It only
//! prepares data for the baseline Picker UI and, after one explicit same-round
//! user action, returns a data-only ConfirmedDraft. It has no side effects:
//! it never calls pending/control/engine/receiver APIs, never enqueues, copies,
//! opens, stats, deletes or otherwise touches a delivered path, and never
//! starts a transfer, window, thread, timer, CLI, IPC or device operation.
//! The only OS-like operation is lexical Path inspection (absolute shape,
//! file name, NUL bytes); there is no std::fs use in this module.
//!
//! Why confirmation is stricter than the legacy picker
//! ---------------------------------------------------
//! Legacy PushWindow assigned the global pending queue as soon as the user
//! chose. pending::matches treats an empty session key as matching every
//! targeted item, and pending::assign_to clones an untargeted path once per
//! selected target. The same path can therefore be taken by the wrong/empty
//! session or duplicated across targets. This pilot does not reproduce that:
//! - multi-target "send selected" is explicitly unsupported; it emits no
//!   ConfirmedDraft and leaves the draft open (it is not reduced to one key);
//! - every confirmation rechecks the exact complete session key against the
//!   lifecycle snapshot supplied at click time: phase must be Running, the
//!   draft's bound engine generation must equal that snapshot's Some(id), and
//!   that key must currently map to EngineState::Connected(_). A stopped,
//!   restarted or different-generation engine invalidates the old draft (see
//!   "Engine-generation binding" below) instead of confirming the same key;
//! - only PickerIntent::SendOne or a SendSelected carrying exactly one key can
//!   confirm, and the result names that one concrete key with the admitted
//!   paths. It is plain data for a later host adapter; nothing is sent here.
//!
//! Draft lifecycle
//! ---------------
//! * stage/stage_with_admission take a host-assigned unique round, delivered
//!   paths and an optional complete target hint. They build a read-only
//!   PickerSnapshot::choose. A hint is pinned verbatim: it never trims,
//!   prefixes or fuzzy-matches and never confirms or auto-selects anything.
//! * refresh rebuilds the displayed PickerSnapshot from the current
//!   LifecycleSnapshot for the same round. It never confirms and never changes
//!   optional checkbox bookkeeping.
//! * handle accepts only intents whose round equals the draft round. Toggle is
//!   the only intent that can change the optional choice bookkeeping, and only
//!   for a key currently offered by the displayed Running snapshot. A stale
//!   Toggle, a refresh, Retry or any other intent cannot add/save a choice.
//! * Retry only refreshes the display and returns an acknowledgement; it never
//!   confirms even when exactly one Connected target is visible.
//! * Cancel and Close dismiss this draft only. They return no ConfirmedDraft,
//!   do not enqueue and do not delete/clear the staged paths or any file.
//! * A successful confirmation is one-shot: the draft becomes inactive, and
//!   replaying the same/late intent returns DraftOutcome::Inactive. The host
//!   remains responsible for its own later queue/target APIs.
//!
//! Engine-generation binding (why a restart invalidates the draft)
//! --------------------------------------------------------------
//! A session key alone is not enough: after an engine restart the same key
//! (for example the same ADB serial) may be Connected again in a new worker
//! generation. Confirming an old draft against that new generation would
//! silently cross the stop/start boundary the user saw when opening it.
//! Therefore every draft has a generation binding:
//! * A draft staged while the lifecycle is Running with generation Some(id)
//!   is bound to id immediately. A draft staged while Stopped/Stopping (or
//!   while Running lacks a generation id) is displayable but unbound, which
//!   is how the initial empty picker window can stay observable. It cannot
//!   confirm anything yet.
//! * The first later Running snapshot carrying Some(id), seen through either
//!   refresh or handle, binds an unbound open draft to id. Binding happens
//!   at that early observation, before Toggle/Retry/dismiss/confirm logic.
//!   A Running snapshot without a generation never binds anything.
//! * Once bound to id, observing Stopping, Stopped, Running without a
//!   generation id, or Running with a different Some(other) expires the draft
//!   permanently. That early observation happens in every refresh and every
//!   handle call before any action is applied. An expired draft never
//!   rebinds, even if the very same device key is Connected in a later
//!   generation; every further handle call reports DraftOutcome::Expired and
//!   the display is an empty Choose snapshot. It is not open, confirmed or
//!   dismissible any more.
//! * ConfirmedDraft records the bound generation as data evidence only.
//!   Nothing is sent, queued or scheduled by this module, and callers must
//!   still treat the receipt as an inert description of what was confirmed.
//! The supplied lifecycle snapshot must be the host's current one at each
//! call; this module cannot inspect the engine itself.
//!
//! Session and path admission
//! --------------------------
//! Lifecycle keys are opaque full strings (ADB serials, ip:port, ...). Blank
//! keys are hidden and never confirmable. Display names/statuses below mirror
//! the baseline push-device helpers, but the full key, not the fallback name,
//! is always the identity. Without a hint, all non-blank sessions of a Running
//! lifecycle are shown (including Retrying/Blocked rows with their baseline
//! status), yet only a Connected key can confirm. With a hint only the exact
//! hinted key is offered. If it is absent/not Connected the picker can show an
//! empty or unavailable row and Retry/refresh may reveal it later; confirmation
//! still needs a fresh explicit click after it becomes Connected.
//!
//! Built-in path checks are lexical only: non-empty absolute path with a file
//! name and no NUL. A finite delivery that repeats the very same PathBuf value
//! (Rust Path Eq/Hash, e.g. the identical C:\dir\name.bin twice) is rejected
//! as DraftReject::DuplicatePath. This is not alias detection: no
//! canonicalization is done and case, short-name, symlink/junction or
//! differently spelled aliases are neither detected nor claimed to be solved.
//! stage_with_admission adds the host's injected authorization
//! predicate (for example an allowlist for authorized drop placeholders). The
//! predicate and this module only inspect synthetic or real Path values; they
//! never open/read user file contents. Input is consumed lazily and bounded by
//! MAX_DRAFT_PATHS, so an oversized/infinite iterator is rejected after at most
//! MAX_DRAFT_PATHS + 1 pulls instead of being collected forever.

use std::path::{Path, PathBuf};

use hfx_receiver::engine::EngineState;

use super::lifecycle::{LifecyclePhase, LifecycleSnapshot};
use super::picker::{PickerDevice, PickerIntent, PickerSnapshot, SessionKey};

/// Largest delivered batch accepted by one staging call. The collector pulls
/// at most this many items plus one overflow probe from an iterator.
pub const MAX_DRAFT_PATHS: usize = 4096;

/// Why staging produced no draft. No lifecycle, queue or filesystem state was
/// changed when any of these is returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DraftReject {
    EmptyPaths,
    TooManyPaths {
        max: usize,
    },
    /// Empty path, drive/share root without a file name, or embedded NUL.
    InvalidPath {
        index: usize,
        path: PathBuf,
    },
    /// Lexically relative paths are not accepted from a delivery.
    RelativePath {
        index: usize,
        path: PathBuf,
    },
    /// The injected authorization predicate refused this exact path.
    UnadmittedPath {
        index: usize,
        path: PathBuf,
    },
    /// The finite delivery repeated the same PathBuf value; index is the later
    /// occurrence, first_index the earliest one. This is only PathBuf equality
    /// (Path Eq/Hash), never alias, case, short-name or symlink resolution.
    DuplicatePath {
        index: usize,
        first_index: usize,
        path: PathBuf,
    },
    /// Some hint was supplied but it is blank/whitespace only. A bad hint is
    /// rejected, never silently treated as "no hint" (which would widen intent).
    InvalidTargetHint,
}

impl DraftReject {
    /// Short host-displayable explanation; no action is implied.
    pub fn message(&self) -> String {
        match self {
            Self::EmptyPaths => "没有可发送的文件".to_owned(),
            Self::TooManyPaths { max } => format!("一次确认的文件数量超过上限（{max}）"),
            Self::InvalidPath { path, .. } => format!("路径无效：{}", path.display()),
            Self::RelativePath { path, .. } => format!("只接受绝对路径：{}", path.display()),
            Self::UnadmittedPath { path, .. } => format!("路径未获授权：{}", path.display()),
            Self::DuplicatePath {
                index,
                first_index,
                path,
            } => format!(
                "投递列表包含重复路径（第 {} 项与第 {} 项相同）：{}",
                first_index + 1,
                index + 1,
                path.display()
            ),
            Self::InvalidTargetHint => "目标提示不是完整的会话键".to_owned(),
        }
    }
}

/// Data-only result of one successful explicit confirmation. It is a receipt
/// for a future host adapter, not an enqueue/transfer command. Fields stay
/// private so safe instances can only come from the guard below.
///
/// generation is evidence of which engine worker generation the draft was
/// bound to when the user confirmed. It is plain data: carrying it never
/// sends, queues or authorizes anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmedDraft {
    round: u64,
    generation: u64,
    paths: Vec<PathBuf>,
    key: SessionKey,
}

impl ConfirmedDraft {
    pub fn round(&self) -> u64 {
        self.round
    }

    /// The bound engine generation id the draft was confirmed against. This is
    /// evidence only, never a command to start/stop/reuse a generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Exact admitted delivery paths in their original order. Every entry is
    /// distinct by PathBuf equality; no filesystem canonicalization,
    /// expansion, metadata read or alias resolution happened.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// The single concrete full session key the user explicitly targeted.
    pub fn key(&self) -> &SessionKey {
        &self.key
    }

    /// Owned form for a later host adapter: (round, paths, key). Use
    /// generation()/into_parts_with_generation() when the generation evidence
    /// must be carried along with the data.
    pub fn into_parts(self) -> (u64, Vec<PathBuf>, SessionKey) {
        (self.round, self.paths, self.key)
    }

    /// Owned evidence-preserving form for a later host adapter:
    /// (round, generation, paths, key). Still plain data, nothing is sent.
    pub fn into_parts_with_generation(self) -> (u64, u64, Vec<PathBuf>, SessionKey) {
        (self.round, self.generation, self.paths, self.key)
    }
}

/// Why an explicit SendOne / single-key SendSelected was refused. The draft is
/// left open in every case so a later valid explicit action may still succeed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmRefusal {
    /// SendSelected with no keys (the picker view should not normally emit it).
    EmptySelection,
    /// The candidate key is blank or otherwise unusable as a session identity.
    InvalidTarget { key: SessionKey },
    /// The draft was staged for a specific complete target hint and the action
    /// names a different key.
    OutsideTargetHint { key: SessionKey, hint: SessionKey },
    /// The lifecycle snapshot at click time was not Running.
    LifecycleNotRunning { phase: LifecyclePhase },
    /// The exact key is absent from the current snapshot or its state is not
    /// EngineState::Connected(_) (Waiting/Retrying/Blocked/Stopped are refused).
    TargetNotConnected { key: SessionKey },
    /// The click-time snapshot is Running, but this draft has not been bound
    /// to a concrete engine generation id. A Running snapshot carrying no
    /// generation never makes a draft confirmable; the draft stays open and
    /// may bind on a later Running snapshot that carries Some(id).
    DraftNotBound { generation: Option<u64> },
    /// Defensive consistency refusal: the draft is bound to one generation
    /// while the click-time snapshot reports another. Public handle/refresh
    /// expire such a draft before confirmation is attempted.
    GenerationMismatch { bound: u64, current: u64 },
}

impl ConfirmRefusal {
    pub fn message(&self) -> String {
        match self {
            Self::EmptySelection => "没有选中的发送目标".to_owned(),
            Self::InvalidTarget { .. } => "发送目标无效".to_owned(),
            Self::OutsideTargetHint { .. } => "所选设备与投递目标提示不匹配".to_owned(),
            Self::LifecycleNotRunning { .. } => "接收服务当前未运行，无法确认发送".to_owned(),
            Self::TargetNotConnected { key } => format!("设备当前未连接：{key}"),
            Self::DraftNotBound { .. } => {
                "发送草稿尚未绑定到接收服务的运行实例，无法确认发送".to_owned()
            }
            Self::GenerationMismatch { .. } => {
                "接收服务运行实例已更换，原发送草稿已失效".to_owned()
            }
        }
    }
}

/// Result of presenting one PickerIntent to the draft. Only Confirmed carries
/// data suitable for later delivery; all other variants are observations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DraftOutcome {
    /// Confirmed is one-shot and already marked this draft inactive.
    Confirmed(ConfirmedDraft),
    /// Matching-round Toggle changed only optional checkbox bookkeeping.
    ChoiceChanged {
        round: u64,
        key: SessionKey,
        selected: bool,
    },
    /// Toggle could not name an offered row in the current Running snapshot.
    ChoiceNotOffered { round: u64, key: SessionKey },
    /// Stale or wrong-round action. Nothing at all was changed.
    StaleRound { expected: u64, got: u64 },
    /// Retry was acknowledged; the display was refreshed for the current
    /// lifecycle, no send occurred and the draft remains open.
    Retry { round: u64 },
    /// Cancel or Close dismissed the draft. No confirm, enqueue or delete.
    Dismissed { round: u64 },
    /// This draft was bound to bound_generation and has observed the engine
    /// Stopping, Stopped, or Running in a different generation (or a Running
    /// snapshot without a generation). The draft is permanently expired and
    /// never recognises the same device key again. Nothing was confirmed,
    /// enqueued, sent, cancelled, dismissed or deleted by this outcome, and
    /// every later handle call on the expired draft reports Expired again.
    Expired { round: u64, bound_generation: u64 },
    /// Multi-target send-selected is deliberately unsupported. The draft is
    /// still open and its paths/choices are intact; no target was chosen.
    MultiTargetUnsupported { round: u64, count: usize },
    /// Explicit single-target send did not pass current revalidation.
    Refused { round: u64, reason: ConfirmRefusal },
    /// A Sending-screen intent (CancelSend) or another non-Choose control was
    /// presented to this Choose-only draft. It is inert here: nothing is
    /// cancelled, confirmed, dismissed or changed.
    NotApplicable { round: u64 },
    /// Draft already confirmed or dismissed; late/replayed intents do nothing.
    /// Expired drafts report DraftOutcome::Expired instead.
    Inactive,
}

impl DraftOutcome {
    /// Short host-displayable explanation. Confirmed wording explicitly says
    /// the draft is only confirmed, not queued or sent.
    pub fn message(&self) -> String {
        match self {
            Self::Confirmed(confirmed) => {
                format!("草稿已确认，目标：{}（尚未入队）", confirmed.key())
            }
            Self::ChoiceChanged { selected: true, .. } => "已勾选设备".to_owned(),
            Self::ChoiceChanged {
                selected: false, ..
            } => "已取消勾选设备".to_owned(),
            Self::ChoiceNotOffered { .. } => "该设备不在当前可选列表中".to_owned(),
            Self::StaleRound { .. } => "这是上一轮的操作，已忽略".to_owned(),
            Self::Retry { .. } => "已请求重试刷新设备列表".to_owned(),
            Self::Dismissed { .. } => "已关闭发送选择，未入队也未删除文件".to_owned(),
            Self::Expired { .. } => {
                "接收服务已停止或重启，该发送草稿已失效，请重新选择（未入队）".to_owned()
            }
            Self::MultiTargetUnsupported { .. } => {
                "暂不支持同时发送到多台设备，草稿仍保留".to_owned()
            }
            Self::Refused { reason, .. } => reason.message(),
            Self::NotApplicable { .. } => "该操作不适用于当前选择设备的草稿".to_owned(),
            Self::Inactive => "该发送草稿已结束".to_owned(),
        }
    }

    pub fn confirmed(&self) -> Option<&ConfirmedDraft> {
        match self {
            Self::Confirmed(confirmed) => Some(confirmed),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DraftState {
    /// Still presented. Its generation binding may be awaiting the first
    /// Running snapshot with Some(id) or already bound to that id.
    Open,
    /// A bound draft observed Stopping/Stopped/a different or missing
    /// generation. Terminal; never rebound, confirmed or dismissed.
    Expired {
        bound_generation: u64,
    },
    Confirmed,
    Dismissed,
}

/// Pure staging model for one Explorer delivery / one Picker round.
/// Deliberately not Clone: use one draft instance per unique round and present
/// each user action to that instance once.
#[derive(Debug)]
pub struct PilotSendDraft {
    round: u64,
    paths: Vec<PathBuf>,
    target_hint: Option<SessionKey>,
    choices: Vec<SessionKey>,
    display: PickerSnapshot,
    state: DraftState,
    /// Engine generation evidence. None until the draft first observes a
    /// Running lifecycle snapshot carrying Some(id); then permanently Some(id)
    /// as data. Only an Open draft bound to the same id as the current
    /// Running snapshot can confirm.
    binding: Option<u64>,
}

impl PilotSendDraft {
    /// Stage a delivery with the built-in lexical path checks only.
    ///
    /// Paths are pulled lazily from delivered and accepted only while there are
    /// at most MAX_DRAFT_PATHS of them; repeating the identical PathBuf value
    /// is rejected as DuplicatePath. target_hint, when present, is an exact
    /// complete session key pinned verbatim. A Running lifecycle snapshot with
    /// Some(generation) binds the new draft immediately; a stopped/stopping or
    /// generation-less snapshot only yields an observable unbound draft with
    /// an empty Choose display. Nothing is confirmed or auto-selected here.
    pub fn stage<I>(
        round: u64,
        delivered: I,
        target_hint: Option<&str>,
        lifecycle: &LifecycleSnapshot,
    ) -> Result<Self, DraftReject>
    where
        I: IntoIterator,
        I::Item: Into<PathBuf>,
    {
        Self::stage_with_admission(round, delivered, target_hint, lifecycle, |_: &Path| true)
    }

    /// Same staging with a host-injected pure admission predicate. It is called
    /// once per lexically valid pulled path before that path is kept. A false
    /// result rejects the whole delivery as UnadmittedPath. The predicate must
    /// not read user files; this module never does either.
    pub fn stage_with_admission<I, F>(
        round: u64,
        delivered: I,
        target_hint: Option<&str>,
        lifecycle: &LifecycleSnapshot,
        admit: F,
    ) -> Result<Self, DraftReject>
    where
        I: IntoIterator,
        I::Item: Into<PathBuf>,
        F: FnMut(&Path) -> bool,
    {
        let target_hint = match target_hint {
            None => None,
            Some(raw) => {
                let key = SessionKey::new(raw);
                if !key.is_valid() {
                    return Err(DraftReject::InvalidTargetHint);
                }
                Some(key)
            }
        };
        let paths = collect_paths(delivered, admit)?;
        let mut draft = Self {
            round,
            paths,
            target_hint,
            choices: Vec::new(),
            // Placeholder overwritten by the display built from this very
            // snapshot below; staging also performs the early binding step.
            display: PickerSnapshot::choose(round, String::new(), Vec::new()),
            state: DraftState::Open,
            binding: None,
        };
        draft.observe_generation(lifecycle);
        draft.display = draft.build_display(lifecycle);
        Ok(draft)
    }

    pub fn round(&self) -> u64 {
        self.round
    }

    /// Admitted staged paths, unchanged from delivery order and distinct by
    /// PathBuf equality. Still present after dismissal or expiry: neither
    /// deletes or moves files.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Exact full pinned target hint, if staging was given one.
    pub fn target_hint(&self) -> Option<&SessionKey> {
        self.target_hint.as_ref()
    }

    /// The last PickerSnapshot built by staging/refresh. This is the only thing
    /// intended for display; it always stays on the baseline Choose screen.
    /// An expired draft displays an empty Choose snapshot (no selectable rows).
    pub fn snapshot(&self) -> &PickerSnapshot {
        &self.display
    }

    pub fn is_open(&self) -> bool {
        self.state == DraftState::Open
    }

    pub fn is_confirmed(&self) -> bool {
        self.state == DraftState::Confirmed
    }

    pub fn is_dismissed(&self) -> bool {
        self.state == DraftState::Dismissed
    }

    /// True after the draft was bound to a generation and then observed
    /// Stopping, Stopped, Running without a generation, or a different
    /// generation. Terminal: an expired draft can never confirm or rebind.
    pub fn is_expired(&self) -> bool {
        matches!(self.state, DraftState::Expired { .. })
    }

    /// Engine generation evidence held as plain data: Some(id) once this draft
    /// has bound to its first Running snapshot carrying generation Some(id).
    /// The value is retained after expiry, confirmation or dismissal for
    /// diagnostics only. It is not a live-engine assertion and never makes an
    /// expired draft confirmable. None means the first concrete Running
    /// generation has not been observed yet.
    pub fn bound_generation(&self) -> Option<u64> {
        self.binding
    }

    /// Optional checkbox bookkeeping for this round. Only a same-round Toggle
    /// on an offered row changes this list; refresh never changes it. It is
    /// never used as confirmation authority or as a target list.
    pub fn chosen_keys(&self) -> &[SessionKey] {
        &self.choices
    }

    pub fn is_chosen(&self, key: &SessionKey) -> bool {
        self.choices.contains(key)
    }

    /// Rebuild the display from the current lifecycle for this same round.
    /// Before anything is displayed this observes the engine generation: an
    /// unbound open draft binds to the first Running snapshot with Some(id);
    /// a bound draft permanently expires on Stopping/Stopped/a missing or
    /// different generation. Device rows/statuses follow the current snapshot
    /// only while the draft is open and bound to that same generation;
    /// optional choices are untouched; no confirmation/enqueue is possible
    /// from this method alone.
    pub fn refresh(&mut self, lifecycle: &LifecycleSnapshot) -> PickerSnapshot {
        if self.state == DraftState::Open {
            self.observe_generation(lifecycle);
            self.display = self.build_display(lifecycle);
        }
        self.display.clone()
    }

    /// Present one picker intent. The lifecycle argument must be the current
    /// snapshot at the moment of the action; confirmation uses it directly and
    /// never trusts the earlier display or the optional choice bookkeeping.
    /// Generation binding or expiry is observed first for every matching-round
    /// intent, before Toggle/Retry/dismiss/CancelSend/confirm logic runs.
    pub fn handle(&mut self, intent: PickerIntent, lifecycle: &LifecycleSnapshot) -> DraftOutcome {
        if let DraftState::Expired { bound_generation } = self.state {
            return DraftOutcome::Expired {
                round: self.round,
                bound_generation,
            };
        }
        if self.state != DraftState::Open {
            return DraftOutcome::Inactive;
        }
        let got = intent_round(&intent);
        if got != self.round {
            return DraftOutcome::StaleRound {
                expected: self.round,
                got,
            };
        }
        // A matching-round interaction may ask the display to track current
        // device state. This early observation binds an unbound draft on its
        // first concrete Running generation, or expires a bound draft whose
        // generation is stopping/stopped/gone. It never confirms by itself.
        self.refresh(lifecycle);
        if let DraftState::Expired { bound_generation } = self.state {
            // This action was the first to observe the loss. Do not toggle,
            // acknowledge Retry, dismiss, cancel or confirm anything.
            return DraftOutcome::Expired {
                round: self.round,
                bound_generation,
            };
        }
        let round = self.round;
        match intent {
            PickerIntent::Toggle { key, .. } => {
                if !self.offers(&key, lifecycle) {
                    DraftOutcome::ChoiceNotOffered { round, key }
                } else if let Some(index) = self.choices.iter().position(|chosen| chosen == &key) {
                    self.choices.remove(index);
                    DraftOutcome::ChoiceChanged {
                        round,
                        key,
                        selected: false,
                    }
                } else {
                    self.choices.push(key.clone());
                    DraftOutcome::ChoiceChanged {
                        round,
                        key,
                        selected: true,
                    }
                }
            }
            PickerIntent::Retry { .. } => DraftOutcome::Retry { round },
            // This draft only ever displays Choose. A Sending-screen CancelSend
            // is not a confirmation, dismissal or cancellation of anything here.
            PickerIntent::CancelSend { .. } => DraftOutcome::NotApplicable { round },
            PickerIntent::Cancel { .. } | PickerIntent::Close { .. } => {
                self.state = DraftState::Dismissed;
                DraftOutcome::Dismissed { round }
            }
            PickerIntent::SendOne { key, .. } => self.try_confirm(key, lifecycle),
            PickerIntent::SendSelected { keys, .. } => {
                if keys.len() > 1 {
                    // Deliberately no fallback to first/any key and no mutation
                    // of state: multi-target is unsupported, draft stays open.
                    DraftOutcome::MultiTargetUnsupported {
                        round,
                        count: keys.len(),
                    }
                } else if let Some(key) = keys.into_iter().next() {
                    self.try_confirm(key, lifecycle)
                } else {
                    DraftOutcome::Refused {
                        round,
                        reason: ConfirmRefusal::EmptySelection,
                    }
                }
            }
        }
    }

    fn try_confirm(&mut self, key: SessionKey, lifecycle: &LifecycleSnapshot) -> DraftOutcome {
        let round = self.round;
        let refuse = |reason| DraftOutcome::Refused { round, reason };
        if !key.is_valid() {
            return refuse(ConfirmRefusal::InvalidTarget { key });
        }
        if let Some(hint) = &self.target_hint {
            if hint != &key {
                return refuse(ConfirmRefusal::OutsideTargetHint {
                    key,
                    hint: hint.clone(),
                });
            }
        }
        if !lifecycle.is_running() {
            return refuse(ConfirmRefusal::LifecycleNotRunning {
                phase: lifecycle.phase,
            });
        }
        // Only an Open draft bound to a concrete generation equal to the
        // click-time Running snapshot may confirm. handle() observes the
        // generation before reaching here, so these are fail-closed guards.
        let Some(bound) = self.binding else {
            return refuse(ConfirmRefusal::DraftNotBound {
                generation: lifecycle.generation,
            });
        };
        let Some(current) = lifecycle.generation else {
            return refuse(ConfirmRefusal::DraftNotBound { generation: None });
        };
        if bound != current {
            return refuse(ConfirmRefusal::GenerationMismatch { bound, current });
        }
        if !matches!(
            lifecycle.sessions.get(key.as_str()),
            Some(EngineState::Connected(_))
        ) {
            return refuse(ConfirmRefusal::TargetNotConnected { key });
        }
        let confirmed = ConfirmedDraft {
            round,
            generation: bound,
            paths: self.paths.clone(),
            key,
        };
        self.state = DraftState::Confirmed;
        DraftOutcome::Confirmed(confirmed)
    }

    /// Early, pure observation of the engine generation binding. Called from
    /// staging, refresh and (through refresh) the top of every matching-round
    /// handle call. It never confirms and never uses the session map: only the
    /// lifecycle phase and generation id decide binding or expiry.
    ///
    /// * Unbound + Running/Some(id) binds to id.
    /// * Bound(bound) + Running/Some(id) stays bound only when id == bound.
    /// * Bound + anything else (Stopping, Stopped, Running/None, Running with
    ///   another id) expires permanently.
    /// * Unbound + anything else stays open but unbound (not confirmable).
    fn observe_generation(&mut self, lifecycle: &LifecycleSnapshot) {
        if self.state != DraftState::Open {
            return;
        }
        match (self.binding, lifecycle.phase, lifecycle.generation) {
            (None, LifecyclePhase::Running, Some(generation)) => {
                self.binding = Some(generation);
            }
            (Some(bound), LifecyclePhase::Running, Some(generation)) if bound == generation => {}
            (Some(bound), _, _) => {
                self.state = DraftState::Expired {
                    bound_generation: bound,
                };
            }
            (None, _, _) => {}
        }
    }

    /// An open draft is live only while the snapshot is Running with the very
    /// generation it is bound to. Unbound, expired and terminal drafts have no
    /// live rows.
    fn is_live_for(&self, lifecycle: &LifecycleSnapshot) -> bool {
        self.state == DraftState::Open
            && lifecycle.is_running()
            && matches!((self.binding, lifecycle.generation), (Some(bound), Some(current)) if bound == current)
    }

    /// Optional Toggle bookkeeping is offered only for a valid full key on a
    /// currently displayed row of this live, generation-matched draft (and
    /// matching the exact pin, if any). It is never confirmation authority.
    fn offers(&self, key: &SessionKey, lifecycle: &LifecycleSnapshot) -> bool {
        self.is_live_for(lifecycle)
            && key.is_valid()
            && self.target_hint.as_ref().map_or(true, |hint| hint == key)
            && lifecycle.sessions.contains_key(key.as_str())
    }

    /// Build the read-only Choose projection for the draft's current state.
    /// Rows exist only for a live, generation-matched draft; unbound, expired
    /// and terminal drafts show an empty Choose snapshot so no stale or new
    /// generation row is ever presented as selectable for an old draft.
    fn build_display(&self, lifecycle: &LifecycleSnapshot) -> PickerSnapshot {
        if !self.is_live_for(lifecycle) {
            return empty_choose(self.round, &self.paths);
        }
        build_snapshot(
            self.round,
            &self.paths,
            self.target_hint.as_ref(),
            lifecycle,
        )
    }
}

/// Bound the input without waiting for an infinite iterator to end. At most
/// MAX_DRAFT_PATHS valid paths are kept; the next item always rejects. Once a
/// finite list has passed shape/admission checks, repeating the identical
/// PathBuf value is rejected as DuplicatePath. Checking duplicates after the
/// bounded pull keeps an infinite stream of one repeated value bounded by
/// TooManyPaths without ever collecting it. Only PathBuf Eq/Hash is used; no
/// alias resolution or filesystem access of any kind occurs.
fn collect_paths<I, F>(delivered: I, mut admit: F) -> Result<Vec<PathBuf>, DraftReject>
where
    I: IntoIterator,
    I::Item: Into<PathBuf>,
    F: FnMut(&Path) -> bool,
{
    let mut paths = Vec::new();
    for item in delivered {
        if paths.len() == MAX_DRAFT_PATHS {
            return Err(DraftReject::TooManyPaths {
                max: MAX_DRAFT_PATHS,
            });
        }
        let path: PathBuf = item.into();
        let index = paths.len();
        check_path(&path, index)?;
        if !admit(&path) {
            return Err(DraftReject::UnadmittedPath { index, path });
        }
        paths.push(path);
    }
    if paths.is_empty() {
        return Err(DraftReject::EmptyPaths);
    }
    reject_duplicate_paths(&paths)?;
    Ok(paths)
}

/// Reject a repeated PathBuf value by Rust Path equality only. The first
/// duplicate in delivery order is reported together with its earliest index.
fn reject_duplicate_paths(paths: &[PathBuf]) -> Result<(), DraftReject> {
    let mut seen = std::collections::HashSet::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        if !seen.insert(path) {
            let first_index = paths[..index]
                .iter()
                .position(|earlier| earlier == path)
                .expect("PathBuf Hash/Eq consistency guarantees an earlier equal entry");
            return Err(DraftReject::DuplicatePath {
                index,
                first_index,
                path: path.clone(),
            });
        }
    }
    Ok(())
}

/// Lexical path shape only. Never consults the filesystem, environment or any
/// authorization state; injected admission is the host-owned policy hook.
fn check_path(path: &Path, index: usize) -> Result<(), DraftReject> {
    let invalid_shape = path.as_os_str().is_empty()
        || path.file_name().is_none()
        || path.as_os_str().to_string_lossy().contains('\0');
    if invalid_shape {
        return Err(DraftReject::InvalidPath {
            index,
            path: path.to_path_buf(),
        });
    }
    if !path.is_absolute() {
        return Err(DraftReject::RelativePath {
            index,
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn intent_round(intent: &PickerIntent) -> u64 {
    match intent {
        PickerIntent::Toggle { round, .. }
        | PickerIntent::SendOne { round, .. }
        | PickerIntent::SendSelected { round, .. }
        | PickerIntent::Cancel { round }
        | PickerIntent::Retry { round }
        | PickerIntent::CancelSend { round }
        | PickerIntent::Close { round } => *round,
    }
}

/// Empty Choose projection for an unbound/expired/terminal draft. It still
/// carries the same round and file-count summary so the host can keep showing
/// the picker window while no device row is offered.
fn empty_choose(round: u64, paths: &[PathBuf]) -> PickerSnapshot {
    PickerSnapshot::choose(round, format!("{} 个文件", paths.len()), Vec::new())
}

/// Read-only projection to the baseline Choose snapshot. Only called for an
/// open draft bound to the lifecycle's current Running generation. Size bytes
/// are not fabricated: without filesystem reads the summary is the file count.
fn build_snapshot(
    round: u64,
    paths: &[PathBuf],
    target_hint: Option<&SessionKey>,
    lifecycle: &LifecycleSnapshot,
) -> PickerSnapshot {
    let devices = if lifecycle.is_running() {
        lifecycle
            .sessions
            .iter()
            .filter(|(key, _)| !key.trim().is_empty())
            .filter(|(key, _)| target_hint.map_or(true, |hint| hint.as_str() == key.as_str()))
            .map(|(key, state)| {
                PickerDevice::new(
                    SessionKey::new(key.as_str()),
                    fallback_device_name(key),
                    status_text(state),
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    PickerSnapshot::choose(round, format!("{} 个文件", paths.len()), devices)
}

/// Baseline fallback display name. It is presentation only; PickerDevice.key
/// remains the complete exact session key.
fn fallback_device_name(key: &str) -> String {
    if let Ok(address) = key.parse::<std::net::SocketAddr>() {
        return address.ip().to_string();
    }
    key.chars().take(8).collect()
}

/// Baseline PushWindow row status copy.
fn status_text(state: &EngineState) -> String {
    match state {
        EngineState::Connected(channels) => format!("已连接 · {} 条通道", channels.len()),
        EngineState::Waiting(_) => "正在连接…".to_owned(),
        EngineState::Retrying(_) => "连不上 · 重试中".to_owned(),
        EngineState::Blocked(_) => "未配对 · 不会自动重试".to_owned(),
        EngineState::Stopped => "已断开".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::picker::PickerStage;
    use super::*;
    use std::cell::RefCell;

    const KEY_A: &str = "R5CT12345ABCDEFG";
    const KEY_B: &str = "R5CT98765ZYXWVUT";
    const KEY_C: &str = "192.168.3.117:5740";

    fn key(value: &str) -> SessionKey {
        SessionKey::new(value)
    }

    fn connected(channels: &[&str]) -> EngineState {
        EngineState::Connected(channels.iter().map(|name| (*name).to_owned()).collect())
    }

    fn running(sessions: Vec<(&str, EngineState)>) -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase: LifecyclePhase::Running,
            generation: Some(7),
            sessions: sessions
                .into_iter()
                .map(|(session, state)| (session.to_owned(), state))
                .collect(),
        }
    }

    fn two_running() -> LifecycleSnapshot {
        running(vec![
            (KEY_A, connected(&["usb", "wifi"])),
            (KEY_B, connected(&["usb"])),
        ])
    }

    /// Synthetic non-existent paths: tests never ask the filesystem about them.
    fn synthetic(name: &str) -> PathBuf {
        PathBuf::from(format!(r"C:\hfx-synthetic-fixtures\{name}"))
    }

    fn devices(snapshot: &PickerSnapshot) -> &[PickerDevice] {
        match &snapshot.stage {
            PickerStage::Choose { devices } => devices,
            other => panic!("pilot draft must display only Choose, got {other:?}"),
        }
    }

    fn device_keys(snapshot: &PickerSnapshot) -> Vec<&str> {
        devices(snapshot)
            .iter()
            .map(|device| device.key.as_str())
            .collect()
    }

    fn confirmed_draft(outcome: &DraftOutcome) -> &ConfirmedDraft {
        match outcome {
            DraftOutcome::Confirmed(confirmed) => confirmed,
            other => panic!("expected Confirmed, got {other:?}"),
        }
    }

    #[test]
    fn staging_preserves_exact_paths_and_projects_baseline_picker_rows() {
        let lifecycle = running(vec![
            (KEY_C, connected(&["usb", "wifi"])),
            (KEY_A, connected(&["usb", "wifi"])),
        ]);
        let delivered = vec![
            synthetic("photo one.jpg"),
            PathBuf::from(r"\\fileserver\share\clip.mov"),
        ];
        let draft = PilotSendDraft::stage(7, delivered.clone(), None, &lifecycle)
            .expect("synthetic paths are staged without filesystem reads");
        assert_eq!(draft.round(), 7);
        assert!(draft.is_open() && !draft.is_confirmed() && !draft.is_dismissed());
        assert_eq!(
            draft.paths(),
            delivered.as_slice(),
            "paths are verbatim and ordered"
        );
        assert_eq!(draft.target_hint(), None);
        assert!(draft.chosen_keys().is_empty(), "staging never auto-selects");
        assert_eq!(draft.snapshot().round, 7);
        assert_eq!(
            draft.snapshot().summary,
            "2 个文件",
            "no byte size is fabricated"
        );
        // BTreeMap order is lexical, same as baseline sorted_serials.
        assert_eq!(device_keys(draft.snapshot()), vec![KEY_C, KEY_A]);
        let rows = devices(draft.snapshot());
        assert_eq!(rows[0].key, key(KEY_C));
        assert_eq!(
            rows[0].name, "192.168.3.117",
            "ip:port fallback name uses the IP"
        );
        assert_eq!(rows[0].status, "已连接 · 2 条通道");
        assert_eq!(
            rows[1].key,
            key(KEY_A),
            "full key not the 8-char fallback name"
        );
        assert_eq!(rows[1].name, "R5CT1234");
        assert_eq!(rows[1].status, "已连接 · 2 条通道");
        assert!(
            matches!(draft.snapshot().stage, PickerStage::Choose { .. }),
            "baseline Picker structure: a Choose snapshot is the only display object"
        );
    }

    #[test]
    fn staging_displays_all_running_statuses_without_making_them_confirmable() {
        let lifecycle = running(vec![
            (KEY_A, connected(&["usb", "wifi"])),
            (
                "retry-device",
                EngineState::Retrying("temporarily unreachable".into()),
            ),
            ("wait-device", EngineState::Waiting("scanning".into())),
            (
                "blocked-device",
                EngineState::Blocked("pairing rejected".into()),
            ),
            ("stopped-device", EngineState::Stopped),
            ("   ", connected(&["bad-blank-key"])),
        ]);
        let draft = PilotSendDraft::stage(8, vec![synthetic("a.bin")], None, &lifecycle)
            .expect("staging is display-only");
        let rows = devices(draft.snapshot());
        assert_eq!(
            device_keys(draft.snapshot()),
            vec![
                KEY_A,
                "blocked-device",
                "retry-device",
                "stopped-device",
                "wait-device"
            ],
            "blank lifecycle key is hidden; retrying/blocked rows stay visible as baseline"
        );
        assert_eq!(rows[0].status, "已连接 · 2 条通道");
        assert_eq!(rows[1].status, "未配对 · 不会自动重试");
        assert_eq!(rows[2].status, "连不上 · 重试中");
        assert_eq!(rows[3].status, "已断开");
        assert_eq!(rows[4].status, "正在连接…");

        for not_connected in [
            "retry-device",
            "wait-device",
            "blocked-device",
            "stopped-device",
        ] {
            let mut draft = PilotSendDraft::stage(8, vec![synthetic("a.bin")], None, &lifecycle)
                .expect("stage");
            let outcome = draft.handle(
                PickerIntent::SendOne {
                    round: 8,
                    key: key(not_connected),
                },
                &lifecycle,
            );
            assert_eq!(
                outcome,
                DraftOutcome::Refused {
                    round: 8,
                    reason: ConfirmRefusal::TargetNotConnected {
                        key: key(not_connected)
                    }
                }
            );
            assert!(
                draft.is_open() && !draft.is_confirmed(),
                "refusal keeps draft"
            );
        }
    }

    #[test]
    fn empty_and_unbounded_deliveries_are_rejected_without_creating_a_draft() {
        let lifecycle = two_running();
        assert_eq!(
            PilotSendDraft::stage(1, Vec::<PathBuf>::new(), None, &lifecycle).unwrap_err(),
            DraftReject::EmptyPaths
        );

        // An actually infinite iterator: staging must stop pulling at its bound.
        let mut pulled = 0usize;
        let infinite = std::iter::repeat_with(|| {
            pulled += 1;
            synthetic(&format!("overflow-{pulled}.bin"))
        });
        let rejected = PilotSendDraft::stage(1, infinite, None, &lifecycle);
        assert!(matches!(
            rejected,
            Err(DraftReject::TooManyPaths {
                max: MAX_DRAFT_PATHS
            })
        ));
        assert_eq!(
            pulled,
            MAX_DRAFT_PATHS + 1,
            "bounded pulls, no infinite collect"
        );

        // The injected admission predicate is not called once the bound rejects.
        let calls = std::cell::Cell::new(0usize);
        let infinite = std::iter::repeat_with(|| synthetic("again.bin"));
        let rejected = PilotSendDraft::stage_with_admission(1, infinite, None, &lifecycle, |_| {
            calls.set(calls.get() + 1);
            true
        });
        assert!(matches!(rejected, Err(DraftReject::TooManyPaths { .. })));
        assert_eq!(calls.get(), MAX_DRAFT_PATHS);
    }

    #[test]
    fn builtin_admission_rejects_unusable_placeholders_without_reading_files() {
        let lifecycle = two_running();
        let cases = [
            (
                PathBuf::new(),
                DraftReject::InvalidPath {
                    index: 0,
                    path: PathBuf::new(),
                },
            ),
            (
                PathBuf::from("relative-placeholder.txt"),
                DraftReject::RelativePath {
                    index: 0,
                    path: PathBuf::from("relative-placeholder.txt"),
                },
            ),
            (
                PathBuf::from(r"C:\"),
                DraftReject::InvalidPath {
                    index: 0,
                    path: PathBuf::from(r"C:\"),
                },
            ),
            (
                PathBuf::from("C:\\synthetic\\bad\0name.txt"),
                DraftReject::InvalidPath {
                    index: 0,
                    path: PathBuf::from("C:\\synthetic\\bad\0name.txt"),
                },
            ),
        ];
        for (path, expected) in cases {
            assert_eq!(
                PilotSendDraft::stage(3, vec![path], None, &lifecycle).unwrap_err(),
                expected
            );
        }
        // Index is the delivered position; earlier admitted paths are not kept
        // when a later path is rejected.
        assert_eq!(
            PilotSendDraft::stage(
                3,
                vec![synthetic("ok.txt"), PathBuf::from("not-absolute.txt")],
                None,
                &lifecycle
            )
            .unwrap_err(),
            DraftReject::RelativePath {
                index: 1,
                path: PathBuf::from("not-absolute.txt"),
            }
        );
        // A path that does not exist still passes built-in admission: proof
        // that it only inspects the Path value and performs no metadata read.
        assert!(PilotSendDraft::stage(
            3,
            vec![synthetic("definitely-absent.dat")],
            None,
            &lifecycle
        )
        .is_ok());
    }

    #[test]
    fn injected_admission_refuses_unauthorized_placeholders_before_keeping_them() {
        let lifecycle = two_running();
        let allowed = synthetic("allowed.bin");
        let unauthorized = PathBuf::from(r"C:\Users\owner\Documents\not-a-fixture.txt");
        let visited: RefCell<Vec<PathBuf>> = RefCell::new(Vec::new());
        let result = PilotSendDraft::stage_with_admission(
            9,
            vec![allowed.clone(), unauthorized.clone()],
            None,
            &lifecycle,
            |candidate| {
                visited.borrow_mut().push(candidate.to_path_buf());
                candidate.starts_with(Path::new(r"C:\hfx-synthetic-fixtures"))
            },
        );
        assert_eq!(
            result.unwrap_err(),
            DraftReject::UnadmittedPath {
                index: 1,
                path: unauthorized.clone()
            }
        );
        assert_eq!(
            *visited.borrow(),
            vec![allowed.clone(), unauthorized.clone()]
        );
        assert_eq!(
            DraftReject::UnadmittedPath {
                index: 1,
                path: unauthorized
            }
            .message(),
            "路径未获授权：C:\\Users\\owner\\Documents\\not-a-fixture.txt"
        );

        // An authorized synthetic path is kept verbatim. No file or directory
        // in either location is opened, created, queued or deleted.
        let draft = PilotSendDraft::stage_with_admission(
            9,
            vec![allowed.clone()],
            None,
            &lifecycle,
            |candidate| candidate.starts_with(Path::new(r"C:\hfx-synthetic-fixtures")),
        )
        .expect("authorized synthetic path");
        assert_eq!(draft.paths(), &[allowed]);
        assert!(PilotSendDraft::stage_with_admission(
            9,
            vec![synthetic("denied.bin")],
            None,
            &lifecycle,
            |_| false
        )
        .is_err());
    }

    #[test]
    fn target_hint_is_exact_complete_nonblank_and_never_auto_confirms() {
        let lifecycle = two_running();
        for bad in ["", " ", "\t\r\n"] {
            assert_eq!(
                PilotSendDraft::stage(10, vec![synthetic("a.bin")], Some(bad), &lifecycle)
                    .unwrap_err(),
                DraftReject::InvalidTargetHint
            );
        }

        let paths = vec![synthetic("poster.png")];
        let mut draft = PilotSendDraft::stage(10, paths.clone(), Some(KEY_A), &lifecycle)
            .expect("exact full hint");
        assert_eq!(draft.target_hint(), Some(&key(KEY_A)));
        assert_eq!(
            device_keys(draft.snapshot()),
            vec![KEY_A],
            "hint pins offered rows"
        );
        assert!(
            draft.is_open() && !draft.is_confirmed(),
            "hint never confirms"
        );
        assert!(
            draft.chosen_keys().is_empty(),
            "hint never fills optional choices"
        );

        // A different Connected key cannot hijack a hinted draft.
        let wrong = draft.handle(
            PickerIntent::SendOne {
                round: 10,
                key: key(KEY_B),
            },
            &lifecycle,
        );
        assert_eq!(
            wrong,
            DraftOutcome::Refused {
                round: 10,
                reason: ConfirmRefusal::OutsideTargetHint {
                    key: key(KEY_B),
                    hint: key(KEY_A),
                }
            }
        );
        assert!(draft.is_open() && !draft.is_confirmed());
        // Even a single-key selected-send to another key is refused.
        let wrong_selected = draft.handle(
            PickerIntent::SendSelected {
                round: 10,
                keys: vec![key(KEY_B)],
            },
            &lifecycle,
        );
        assert!(matches!(
            wrong_selected,
            DraftOutcome::Refused {
                reason: ConfirmRefusal::OutsideTargetHint { .. },
                ..
            }
        ));
        assert!(draft.paths() == paths.as_slice());

        // Only the explicit same-round click on the pinned live key confirms.
        let outcome = draft.handle(
            PickerIntent::SendOne {
                round: 10,
                key: key(KEY_A),
            },
            &lifecycle,
        );
        let confirmed = confirmed_draft(&outcome);
        assert_eq!(confirmed.round(), 10);
        assert_eq!(confirmed.key(), &key(KEY_A));
        assert_eq!(confirmed.paths(), paths.as_slice());

        // Prefix and trailing-space hints are distinct; neither matches KEY_A.
        for partial in ["R5CT1234", "R5CT12345ABCDEFG "] {
            let mut draft =
                PilotSendDraft::stage(11, vec![synthetic("a.bin")], Some(partial), &lifecycle)
                    .expect("nonblank hint is pinned verbatim");
            assert!(
                devices(draft.snapshot()).is_empty(),
                "no prefix/fuzzy match"
            );
            let refused = draft.handle(
                PickerIntent::SendOne {
                    round: 11,
                    key: key(KEY_B),
                },
                &lifecycle,
            );
            assert!(matches!(
                refused,
                DraftOutcome::Refused {
                    reason: ConfirmRefusal::OutsideTargetHint { .. },
                    ..
                }
            ));
            assert!(draft.is_open() && !draft.is_confirmed());
        }
    }

    #[test]
    fn hinted_target_must_be_connected_at_click_and_can_appear_after_retry() {
        let retrying = running(vec![
            (KEY_A, EngineState::Retrying("waiting for phone".into())),
            (KEY_B, connected(&["usb"])),
        ]);
        let mut draft =
            PilotSendDraft::stage(12, vec![synthetic("clip.mp4")], Some(KEY_A), &retrying)
                .expect("stage pinned hint");
        assert_eq!(device_keys(draft.snapshot()), vec![KEY_A]);
        assert_eq!(devices(draft.snapshot())[0].status, "连不上 · 重试中");
        let refused = draft.handle(
            PickerIntent::SendOne {
                round: 12,
                key: key(KEY_A),
            },
            &retrying,
        );
        assert_eq!(
            refused,
            DraftOutcome::Refused {
                round: 12,
                reason: ConfirmRefusal::TargetNotConnected { key: key(KEY_A) }
            }
        );
        assert!(draft.is_open());
        // Retry does not confirm, even once the device becomes Connected.
        let live = running(vec![
            (KEY_A, connected(&["usb"])),
            (KEY_B, connected(&["usb"])),
        ]);
        assert_eq!(
            draft.handle(PickerIntent::Retry { round: 12 }, &live),
            DraftOutcome::Retry { round: 12 }
        );
        assert_eq!(device_keys(draft.snapshot()), vec![KEY_A]);
        assert_eq!(devices(draft.snapshot())[0].status, "已连接 · 1 条通道");
        assert!(
            draft.is_open() && !draft.is_confirmed(),
            "refresh/Retry never confirms"
        );
        let outcome = draft.handle(
            PickerIntent::SendOne {
                round: 12,
                key: key(KEY_A),
            },
            &live,
        );
        assert_eq!(confirmed_draft(&outcome).key(), &key(KEY_A));

        // Hint absent from sessions: empty picker + Retry, then explicit click.
        let empty_live = running(vec![(KEY_B, connected(&["usb"]))]);
        let mut absent =
            PilotSendDraft::stage(13, vec![synthetic("x.bin")], Some(KEY_A), &empty_live)
                .expect("absent hint is simply not offered yet");
        assert!(devices(absent.snapshot()).is_empty());
        assert!(absent.chosen_keys().is_empty());
        assert_eq!(
            absent.handle(PickerIntent::Retry { round: 13 }, &live),
            DraftOutcome::Retry { round: 13 }
        );
        assert_eq!(device_keys(absent.snapshot()), vec![KEY_A]);
        assert!(!absent.is_confirmed());
        assert_eq!(
            confirmed_draft(&absent.handle(
                PickerIntent::SendOne {
                    round: 13,
                    key: key(KEY_A),
                },
                &live
            ))
            .paths(),
            &[synthetic("x.bin")]
        );
    }

    #[test]
    fn explicit_single_target_click_confirms_only_live_exact_connected_key() {
        let lifecycle = running(vec![
            (KEY_A, connected(&["usb", "wifi"])),
            (KEY_B, connected(&["usb"])),
            (KEY_C, connected(&["wifi"])),
        ]);
        let paths = vec![synthetic("one.txt"), synthetic("two.txt")];
        let mut draft = PilotSendDraft::stage(100, paths.clone(), None, &lifecycle).unwrap();
        assert!(
            draft.is_open() && !draft.is_confirmed(),
            "staging is not confirmation"
        );
        assert!(draft.chosen_keys().is_empty());

        // SendOne names one concrete full key even though peers are Connected.
        let outcome = draft.handle(
            PickerIntent::SendOne {
                round: 100,
                key: key(KEY_B),
            },
            &lifecycle,
        );
        let confirmed = confirmed_draft(&outcome);
        assert_eq!(confirmed.round(), 100);
        assert_eq!(confirmed.key(), &key(KEY_B));
        assert_eq!(confirmed.key().as_str(), KEY_B);
        assert_eq!(confirmed.paths(), paths.as_slice());
        assert!(draft.is_confirmed() && !draft.is_open());
        assert_eq!(
            outcome.message(),
            format!("草稿已确认，目标：{KEY_B}（尚未入队）")
        );
        let owned = confirmed.clone().into_parts();
        assert_eq!(owned.0, 100);
        assert_eq!(owned.1, paths);
        assert_eq!(owned.2, key(KEY_B));

        // One-shot: replaying the release or any later intent is inert.
        assert_eq!(
            draft.handle(
                PickerIntent::SendOne {
                    round: 100,
                    key: key(KEY_B)
                },
                &lifecycle
            ),
            DraftOutcome::Inactive
        );
        assert_eq!(
            draft.handle(PickerIntent::Cancel { round: 100 }, &lifecycle),
            DraftOutcome::Inactive
        );
        assert!(draft.is_confirmed());

        // Single-key SendSelected is also a single explicit target and works.
        let mut selected =
            PilotSendDraft::stage(101, vec![synthetic("s.bin")], None, &lifecycle).unwrap();
        let outcome = selected.handle(
            PickerIntent::SendSelected {
                round: 101,
                keys: vec![key(KEY_C)],
            },
            &lifecycle,
        );
        assert_eq!(confirmed_draft(&outcome).key(), &key(KEY_C));
        assert_eq!(confirmed_draft(&outcome).round(), 101);

        // Current lifecycle is authoritative at click time, not staging/display.
        let mut changed =
            PilotSendDraft::stage(102, vec![synthetic("c.bin")], None, &lifecycle).unwrap();
        let now_retrying = running(vec![
            (KEY_A, EngineState::Retrying("gone".into())),
            (KEY_B, connected(&["usb"])),
            (KEY_C, connected(&["wifi"])),
        ]);
        let refused = changed.handle(
            PickerIntent::SendOne {
                round: 102,
                key: key(KEY_A),
            },
            &now_retrying,
        );
        assert_eq!(
            refused,
            DraftOutcome::Refused {
                round: 102,
                reason: ConfirmRefusal::TargetNotConnected { key: key(KEY_A) }
            }
        );
        assert!(changed.is_open() && !changed.is_confirmed());
        // Display refreshed on that matching action, while draft still awaits
        // an explicit new click; A returning Connected allows that click.
        let display = changed.snapshot();
        let row_a = devices(display)
            .iter()
            .find(|device| device.key == key(KEY_A))
            .expect("retrying A row still displayed");
        assert_eq!(row_a.status, "连不上 · 重试中");
        let back = running(vec![(KEY_A, connected(&["usb"]))]);
        let outcome = changed.handle(
            PickerIntent::SendOne {
                round: 102,
                key: key(KEY_A),
            },
            &back,
        );
        assert_eq!(confirmed_draft(&outcome).key(), &key(KEY_A));

        // Unknown keys, prefixes and trailing whitespace never match.
        for forged in ["R5CT1234", "R5CT12345ABCDEFG ", "r5ct12345abcdefg", ""] {
            let mut draft =
                PilotSendDraft::stage(103, vec![synthetic("d.bin")], None, &lifecycle).unwrap();
            let outcome = draft.handle(
                PickerIntent::SendOne {
                    round: 103,
                    key: key(forged),
                },
                &lifecycle,
            );
            match outcome {
                DraftOutcome::Refused {
                    round: 103,
                    reason: ConfirmRefusal::InvalidTarget { .. },
                } => {
                    assert!(forged.trim().is_empty())
                }
                DraftOutcome::Refused {
                    round: 103,
                    reason: ConfirmRefusal::TargetNotConnected { .. },
                } => {
                    assert!(!forged.trim().is_empty())
                }
                other => panic!("forged key {forged:?} was not refused: {other:?}"),
            }
            assert!(draft.is_open() && !draft.is_confirmed());
        }

        // Once bound to the running generation 7, Stopping or Stopped expires
        // the draft even if a synthetic stale sessions map still says the
        // exact key is Connected. It can never confirm or reopen.
        let stale_map_running_keys = two_running();
        for phase in [LifecyclePhase::Stopping, LifecyclePhase::Stopped] {
            let mut stale = stale_map_running_keys.clone();
            stale.phase = phase;
            let mut draft =
                PilotSendDraft::stage(104, vec![synthetic("e.bin")], None, &lifecycle).unwrap();
            assert_eq!(draft.bound_generation(), Some(7));
            assert!(
                devices(&draft.refresh(&stale)).is_empty(),
                "not Running shows no rows"
            );
            assert!(
                draft.is_expired() && !draft.is_open() && !draft.is_confirmed(),
                "refresh observed loss of the bound generation {phase:?}"
            );
            let outcome = draft.handle(
                PickerIntent::SendOne {
                    round: 104,
                    key: key(KEY_A),
                },
                &stale,
            );
            assert_eq!(
                outcome,
                DraftOutcome::Expired {
                    round: 104,
                    bound_generation: 7
                }
            );
            assert_eq!(
                outcome.message(),
                "接收服务已停止或重启，该发送草稿已失效，请重新选择（未入队）"
            );
            assert!(!draft.is_open() && !draft.is_confirmed() && draft.is_expired());
            assert_eq!(
                draft.paths(),
                &[synthetic("e.bin")],
                "data retained as inert"
            );
        }
    }

    #[test]
    fn multi_target_selected_send_is_unsupported_keeps_draft_and_never_auto_sends() {
        let lifecycle = running(vec![
            (KEY_A, connected(&["usb", "wifi"])),
            (KEY_B, connected(&["usb"])),
            (KEY_C, connected(&["wifi"])),
        ]);
        let paths = vec![synthetic("same-path-for-all.bin")];
        let mut draft = PilotSendDraft::stage(200, paths.clone(), None, &lifecycle).unwrap();
        for selected_key in [KEY_A, KEY_B, KEY_C] {
            assert!(matches!(
                draft.handle(
                    PickerIntent::Toggle {
                        round: 200,
                        key: key(selected_key)
                    },
                    &lifecycle
                ),
                DraftOutcome::ChoiceChanged { selected: true, .. }
            ));
        }
        let chosen_before = draft.chosen_keys().to_vec();
        assert_eq!(chosen_before, vec![key(KEY_A), key(KEY_B), key(KEY_C)]);

        for keys in [
            vec![key(KEY_A), key(KEY_B)],
            vec![key(KEY_A), key(KEY_B), key(KEY_C)],
            vec![key(KEY_A), key(KEY_A)], // duplicates are not silently collapsed
        ] {
            let count = keys.len();
            let outcome = draft.handle(PickerIntent::SendSelected { round: 200, keys }, &lifecycle);
            assert_eq!(
                outcome,
                DraftOutcome::MultiTargetUnsupported { round: 200, count }
            );
            assert_eq!(outcome.message(), "暂不支持同时发送到多台设备，草稿仍保留");
            assert!(outcome.confirmed().is_none());
            assert!(draft.is_open() && !draft.is_confirmed() && !draft.is_dismissed());
            assert_eq!(draft.paths(), paths.as_slice(), "draft data preserved");
            assert_eq!(
                draft.chosen_keys(),
                chosen_before.as_slice(),
                "optional choices intact"
            );
        }

        // Refresh with all three still Connected cannot turn the draft into a send.
        // BTreeMap order is lexical: the ip:port key starts with '1', before 'R'.
        let snapshot = draft.refresh(&lifecycle);
        assert_eq!(device_keys(&snapshot), vec![KEY_C, KEY_A, KEY_B]);
        assert!(draft.is_open() && !draft.is_confirmed());

        // Empty selected-send is refused, not multi and not confirmed.
        assert_eq!(
            draft.handle(
                PickerIntent::SendSelected {
                    round: 200,
                    keys: Vec::new()
                },
                &lifecycle
            ),
            DraftOutcome::Refused {
                round: 200,
                reason: ConfirmRefusal::EmptySelection
            }
        );
        assert!(draft.is_open() && !draft.is_confirmed());
        assert_eq!(draft.chosen_keys(), chosen_before.as_slice());

        // The only way forward is a fresh explicit single-target gesture. A
        // per-row SendOne does not confirm multiple devices or the path copies.
        let outcome = draft.handle(
            PickerIntent::SendOne {
                round: 200,
                key: key(KEY_A),
            },
            &lifecycle,
        );
        let confirmed = confirmed_draft(&outcome);
        assert_eq!(confirmed.key(), &key(KEY_A), "exactly one concrete key");
        assert_eq!(
            confirmed.paths(),
            paths.as_slice(),
            "path list appears exactly once"
        );
        assert_eq!(confirmed.paths().len(), 1);
        assert!(draft.is_confirmed());
    }

    #[test]
    fn cancel_and_close_dismiss_only_and_never_confirm_or_delete() {
        let lifecycle = two_running();
        let paths = vec![synthetic("keep-me.bin"), synthetic("keep-me-too.bin")];
        for dismiss in [
            PickerIntent::Cancel { round: 300 },
            PickerIntent::Close { round: 300 },
        ] {
            let mut draft = PilotSendDraft::stage(300, paths.clone(), None, &lifecycle).unwrap();
            // Optional selection and a Connected target exist, but dismiss wins.
            assert!(matches!(
                draft.handle(
                    PickerIntent::Toggle {
                        round: 300,
                        key: key(KEY_A)
                    },
                    &lifecycle
                ),
                DraftOutcome::ChoiceChanged { selected: true, .. }
            ));
            let outcome = draft.handle(dismiss, &lifecycle);
            assert_eq!(outcome, DraftOutcome::Dismissed { round: 300 });
            assert_eq!(outcome.message(), "已关闭发送选择，未入队也未删除文件");
            assert!(outcome.confirmed().is_none());
            assert!(draft.is_dismissed() && !draft.is_open() && !draft.is_confirmed());
            assert_eq!(
                draft.paths(),
                paths.as_slice(),
                "dismiss never clears/deletes staged paths"
            );
            // No later or replayed gesture can confirm a dismissed draft.
            assert_eq!(
                draft.handle(
                    PickerIntent::SendOne {
                        round: 300,
                        key: key(KEY_A)
                    },
                    &lifecycle
                ),
                DraftOutcome::Inactive
            );
            assert_eq!(
                draft.handle(PickerIntent::Retry { round: 300 }, &lifecycle),
                DraftOutcome::Inactive
            );
            assert!(draft.is_dismissed() && !draft.is_confirmed());
        }

        // A stale-round Cancel/Close cannot dismiss the current draft.
        let mut live = PilotSendDraft::stage(301, paths.clone(), None, &lifecycle).unwrap();
        for stale in [
            PickerIntent::Cancel { round: 300 },
            PickerIntent::Close { round: 300 },
        ] {
            assert_eq!(
                live.handle(stale, &lifecycle),
                DraftOutcome::StaleRound {
                    expected: 301,
                    got: 300
                }
            );
            assert!(live.is_open() && !live.is_dismissed());
        }
        // Sending-screen CancelSend is inert on a Choose-only draft: it is not
        // a confirmation, a dismissal, nor a request to cancel a transfer.
        let mut idle = PilotSendDraft::stage(302, paths.clone(), None, &lifecycle).unwrap();
        let inert = idle.handle(PickerIntent::CancelSend { round: 302 }, &lifecycle);
        assert_eq!(inert, DraftOutcome::NotApplicable { round: 302 });
        assert_eq!(inert.message(), "该操作不适用于当前选择设备的草稿");
        assert!(inert.confirmed().is_none());
        assert!(idle.is_open() && !idle.is_dismissed() && !idle.is_confirmed());
        assert_eq!(idle.paths(), paths.as_slice());
        assert_eq!(
            idle.handle(PickerIntent::CancelSend { round: 301 }, &lifecycle),
            DraftOutcome::StaleRound {
                expected: 302,
                got: 301
            }
        );
        assert!(idle.is_open());

        let outcome = live.handle(
            PickerIntent::SendOne {
                round: 301,
                key: key(KEY_A),
            },
            &lifecycle,
        );
        assert_eq!(confirmed_draft(&outcome).paths(), paths.as_slice());
    }

    #[test]
    fn retry_only_refreshes_display_and_never_confirms_by_itself() {
        let stopped = LifecycleSnapshot {
            phase: LifecyclePhase::Stopped,
            generation: None,
            sessions: std::collections::BTreeMap::new(),
        };
        let paths = vec![synthetic("retry.bin")];
        let mut draft = PilotSendDraft::stage(400, paths.clone(), None, &stopped).unwrap();
        assert!(devices(draft.snapshot()).is_empty());
        assert_eq!(draft.snapshot().round, 400);
        let outcome = draft.handle(PickerIntent::Retry { round: 400 }, &stopped);
        assert_eq!(outcome, DraftOutcome::Retry { round: 400 });
        assert!(outcome.confirmed().is_none());
        assert!(draft.is_open() && !draft.is_confirmed());
        assert!(devices(draft.snapshot()).is_empty());

        // One sole Connected target now appears. Retry still must not send it.
        let sole = running(vec![(KEY_A, connected(&["usb", "wifi"]))]);
        for _ in 0..3 {
            assert_eq!(
                draft.handle(PickerIntent::Retry { round: 400 }, &sole),
                DraftOutcome::Retry { round: 400 }
            );
            assert!(!draft.is_confirmed() && draft.is_open());
        }
        assert_eq!(device_keys(draft.snapshot()), vec![KEY_A]);
        assert!(
            draft.chosen_keys().is_empty(),
            "refresh/Retry never selects"
        );
        assert_eq!(draft.paths(), paths.as_slice());

        // Only a separate explicit click confirms.
        let outcome = draft.handle(
            PickerIntent::SendOne {
                round: 400,
                key: key(KEY_A),
            },
            &sole,
        );
        assert_eq!(confirmed_draft(&outcome).key(), &key(KEY_A));
        assert_eq!(confirmed_draft(&outcome).round(), 400);
        assert_eq!(
            draft.handle(PickerIntent::Retry { round: 400 }, &sole),
            DraftOutcome::Inactive
        );
    }

    #[test]
    fn refresh_preserves_choices_and_only_same_round_toggle_can_change_them() {
        let initial = running(vec![
            (KEY_A, connected(&["usb", "wifi"])),
            (KEY_B, connected(&["usb"])),
        ]);
        let mut draft =
            PilotSendDraft::stage(500, vec![synthetic("choice.bin")], None, &initial).unwrap();
        assert!(draft.chosen_keys().is_empty(), "stage never preselects");

        // Pure refresh cannot introduce any optional choice.
        let refreshed = draft.refresh(&initial);
        assert_eq!(device_keys(&refreshed), vec![KEY_A, KEY_B]);
        assert!(draft.chosen_keys().is_empty());
        assert!(!draft.is_confirmed());

        // Matching-round Toggle on A is the only thing that saves A.
        assert_eq!(
            draft.handle(
                PickerIntent::Toggle {
                    round: 500,
                    key: key(KEY_A)
                },
                &initial
            ),
            DraftOutcome::ChoiceChanged {
                round: 500,
                key: key(KEY_A),
                selected: true
            }
        );
        assert_eq!(draft.chosen_keys(), &[key(KEY_A)]);

        // Wrong-round actions cannot add or remove choices or confirm.
        for stale_round in [499u64, 501u64] {
            assert!(matches!(
                draft.handle(
                    PickerIntent::Toggle {
                        round: stale_round,
                        key: key(KEY_B)
                    },
                    &initial
                ),
                DraftOutcome::StaleRound { expected: 500, .. }
            ));
            assert!(matches!(
                draft.handle(
                    PickerIntent::SendSelected {
                        round: stale_round,
                        keys: vec![key(KEY_A), key(KEY_B)]
                    },
                    &initial
                ),
                DraftOutcome::StaleRound { expected: 500, .. }
            ));
            assert_eq!(
                draft.handle(
                    PickerIntent::SendOne {
                        round: stale_round,
                        key: key(KEY_A)
                    },
                    &initial
                ),
                DraftOutcome::StaleRound {
                    expected: 500,
                    got: stale_round
                }
            );
            assert_eq!(
                draft.handle(PickerIntent::Retry { round: stale_round }, &initial),
                DraftOutcome::StaleRound {
                    expected: 500,
                    got: stale_round
                }
            );
        }
        assert_eq!(draft.chosen_keys(), &[key(KEY_A)]);
        assert!(draft.is_open() && !draft.is_confirmed());

        // Refresh with status/order changes and a newly Connected C: A stays
        // saved because the earlier matching-round Toggle drove it. Refresh
        // itself adds neither B nor the new C.
        let changed = running(vec![
            (KEY_C, connected(&["wifi"])),
            (KEY_A, EngineState::Retrying("temporarily offline".into())),
            (KEY_B, connected(&["usb"])),
        ]);
        let snapshot = draft.refresh(&changed);
        // BTreeMap lexical order: KEY_A ("R5CT...") before KEY_C ("192...")? No:
        // '1' (0x31) sorts before 'R' (0x52), so C precedes A and B.
        assert_eq!(device_keys(&snapshot), vec![KEY_C, KEY_A, KEY_B]);
        assert_eq!(devices(&snapshot)[1].status, "连不上 · 重试中");
        assert_eq!(
            draft.chosen_keys(),
            &[key(KEY_A)],
            "A was saved by earlier Toggle"
        );
        assert!(!draft.is_chosen(&key(KEY_B)), "refresh did not add B");
        assert!(!draft.is_chosen(&key(KEY_C)), "refresh did not add new C");
        assert_eq!(draft.snapshot().round, 500, "refresh keeps the same round");

        // A matching-round Toggle on B now saves B; toggling A again removes A.
        assert_eq!(
            draft.handle(
                PickerIntent::Toggle {
                    round: 500,
                    key: key(KEY_B)
                },
                &changed
            ),
            DraftOutcome::ChoiceChanged {
                round: 500,
                key: key(KEY_B),
                selected: true
            }
        );
        assert_eq!(draft.chosen_keys(), &[key(KEY_A), key(KEY_B)]);
        assert_eq!(
            draft.handle(
                PickerIntent::Toggle {
                    round: 500,
                    key: key(KEY_A)
                },
                &changed
            ),
            DraftOutcome::ChoiceChanged {
                round: 500,
                key: key(KEY_A),
                selected: false
            }
        );
        assert_eq!(draft.chosen_keys(), &[key(KEY_B)]);
        // B is Connected, but optional choice alone never confirms anything.
        assert!(draft.is_open() && !draft.is_confirmed());

        // Refresh again with a Stopping snapshot (generation 7 is still what
        // the helper reports, but the phase left Running): the generation-bound
        // draft is now expired. Optional choices remain inert data only, the
        // display has no rows, and no later Toggle/confirm is processed.
        let mut stopping = changed.clone();
        stopping.phase = LifecyclePhase::Stopping;
        stopping.sessions.clear();
        let expired_display = draft.refresh(&stopping);
        assert!(devices(&expired_display).is_empty());
        assert!(draft.is_expired() && !draft.is_open() && !draft.is_confirmed());
        assert_eq!(draft.bound_generation(), Some(7));
        assert_eq!(draft.chosen_keys(), &[key(KEY_B)]);
        assert_eq!(
            draft.handle(
                PickerIntent::Toggle {
                    round: 500,
                    key: key(KEY_C)
                },
                &stopping
            ),
            DraftOutcome::Expired {
                round: 500,
                bound_generation: 7
            }
        );
        assert_eq!(draft.chosen_keys(), &[key(KEY_B)]);
        assert!(draft.is_expired() && !draft.is_open());
    }

    #[test]
    fn toggle_is_offered_only_for_current_running_rows_and_pinned_hint() {
        let lifecycle = two_running();
        let mut draft =
            PilotSendDraft::stage(600, vec![synthetic("t.bin")], None, &lifecycle).unwrap();
        for bogus in ["", " ", "not-in-lifecycle", "R5CT1234"] {
            let outcome = draft.handle(
                PickerIntent::Toggle {
                    round: 600,
                    key: key(bogus),
                },
                &lifecycle,
            );
            assert_eq!(
                outcome,
                DraftOutcome::ChoiceNotOffered {
                    round: 600,
                    key: key(bogus)
                }
            );
            assert!(draft.chosen_keys().is_empty());
        }
        // Disconnected-but-Running baseline rows are selectable bookkeeping,
        // never confirmable. A matching Toggle saves the optional choice.
        let retry = running(vec![
            (KEY_A, EngineState::Retrying("offline".into())),
            (KEY_B, connected(&["usb"])),
        ]);
        assert!(matches!(
            draft.handle(
                PickerIntent::Toggle {
                    round: 600,
                    key: key(KEY_A)
                },
                &retry
            ),
            DraftOutcome::ChoiceChanged {
                round: 600,
                selected: true,
                ..
            }
        ));
        assert_eq!(draft.chosen_keys(), &[key(KEY_A)]);
        assert_eq!(
            draft.handle(
                PickerIntent::SendOne {
                    round: 600,
                    key: key(KEY_A)
                },
                &retry
            ),
            DraftOutcome::Refused {
                round: 600,
                reason: ConfirmRefusal::TargetNotConnected { key: key(KEY_A) }
            }
        );
        assert!(!draft.is_confirmed());

        // Pinned hint: only that exact key is offered for Toggle.
        let mut pinned =
            PilotSendDraft::stage(601, vec![synthetic("p.bin")], Some(KEY_A), &lifecycle).unwrap();
        assert_eq!(
            pinned.handle(
                PickerIntent::Toggle {
                    round: 601,
                    key: key(KEY_B)
                },
                &lifecycle
            ),
            DraftOutcome::ChoiceNotOffered {
                round: 601,
                key: key(KEY_B)
            }
        );
        assert!(pinned.chosen_keys().is_empty());
        assert!(matches!(
            pinned.handle(
                PickerIntent::Toggle {
                    round: 601,
                    key: key(KEY_A)
                },
                &lifecycle
            ),
            DraftOutcome::ChoiceChanged { selected: true, .. }
        ));
        assert_eq!(pinned.chosen_keys(), &[key(KEY_A)]);
    }

    fn snapshot_with(
        phase: LifecyclePhase,
        generation: Option<u64>,
        sessions: Vec<(&str, EngineState)>,
    ) -> LifecycleSnapshot {
        LifecycleSnapshot {
            phase,
            generation,
            sessions: sessions
                .into_iter()
                .map(|(session, state)| (session.to_owned(), state))
                .collect(),
        }
    }

    fn running_with_generation(
        generation: u64,
        sessions: Vec<(&str, EngineState)>,
    ) -> LifecycleSnapshot {
        snapshot_with(LifecyclePhase::Running, Some(generation), sessions)
    }

    fn stopped_lifecycle() -> LifecycleSnapshot {
        snapshot_with(LifecyclePhase::Stopped, None, Vec::new())
    }

    #[test]
    fn confirmed_draft_carries_generation_evidence_as_data_only() {
        let lifecycle = running(vec![
            (KEY_A, connected(&["usb", "wifi"])),
            (KEY_B, connected(&["usb"])),
        ]);
        let paths = vec![synthetic("evidence-one.bin"), synthetic("evidence-two.bin")];
        let mut draft =
            PilotSendDraft::stage(700, paths.clone(), None, &lifecycle).expect("stage live");
        assert_eq!(draft.bound_generation(), Some(7));
        assert!(draft.is_open() && !draft.is_expired() && !draft.is_confirmed());

        let outcome = draft.handle(
            PickerIntent::SendOne {
                round: 700,
                key: key(KEY_B),
            },
            &lifecycle,
        );
        let confirmed = confirmed_draft(&outcome);
        assert_eq!(confirmed.round(), 700);
        assert_eq!(confirmed.generation(), 7, "generation is bound evidence");
        assert_eq!(confirmed.generation(), draft.bound_generation().unwrap());
        assert_eq!(confirmed.key(), &key(KEY_B));
        assert_eq!(confirmed.paths(), paths.as_slice());
        assert_eq!(
            outcome.message(),
            format!("草稿已确认，目标：{KEY_B}（尚未入队）")
        );
        assert!(draft.is_confirmed() && !draft.is_open() && !draft.is_expired());
        assert_eq!(
            draft.bound_generation(),
            Some(7),
            "binding evidence is retained as data after confirmation"
        );

        let (round, generation, owned_paths, owned_key) =
            confirmed.clone().into_parts_with_generation();
        assert_eq!((round, generation), (700, 7));
        assert_eq!(owned_paths, paths);
        assert_eq!(owned_key, key(KEY_B));
        let (legacy_round, legacy_paths, legacy_key) = confirmed.clone().into_parts();
        assert_eq!(legacy_round, 700);
        assert_eq!(legacy_paths, paths);
        assert_eq!(legacy_key, key(KEY_B));

        // Still one-shot inert data; replay never produces another receipt.
        assert_eq!(
            draft.handle(
                PickerIntent::SendOne {
                    round: 700,
                    key: key(KEY_B)
                },
                &lifecycle
            ),
            DraftOutcome::Inactive
        );
    }

    #[test]
    fn stopped_or_generation_less_draft_is_observable_but_unbound_until_first_running_generation() {
        let stopped = stopped_lifecycle();
        let mut draft =
            PilotSendDraft::stage(701, vec![synthetic("wait.bin")], Some(KEY_A), &stopped)
                .expect("open empty picker while the service is stopped");
        assert!(draft.is_open() && !draft.is_expired() && !draft.is_confirmed());
        assert_eq!(draft.bound_generation(), None);
        assert_eq!(draft.snapshot().round, 701);
        assert_eq!(draft.snapshot().summary, "1 个文件");
        assert!(
            devices(draft.snapshot()).is_empty(),
            "initial stopped open state is observable as an empty Choose snapshot"
        );
        assert!(draft.chosen_keys().is_empty());

        // No non-Running or generation-less snapshot can bind or confirm.
        assert_eq!(
            draft.handle(
                PickerIntent::SendOne {
                    round: 701,
                    key: key(KEY_A)
                },
                &stopped
            ),
            DraftOutcome::Refused {
                round: 701,
                reason: ConfirmRefusal::LifecycleNotRunning {
                    phase: LifecyclePhase::Stopped
                }
            }
        );
        assert_eq!(
            draft.handle(
                PickerIntent::Toggle {
                    round: 701,
                    key: key(KEY_A)
                },
                &stopped
            ),
            DraftOutcome::ChoiceNotOffered {
                round: 701,
                key: key(KEY_A)
            }
        );
        assert_eq!(
            draft.handle(PickerIntent::Retry { round: 701 }, &stopped),
            DraftOutcome::Retry { round: 701 }
        );
        assert_eq!(draft.bound_generation(), None);
        assert!(draft.is_open() && !draft.is_confirmed());

        // Stopping still carries an id in production, but only Running may bind.
        let stopping = snapshot_with(
            LifecyclePhase::Stopping,
            Some(7),
            vec![(KEY_A, connected(&["usb"]))],
        );
        assert!(devices(&draft.refresh(&stopping)).is_empty());
        assert_eq!(draft.bound_generation(), None);
        assert!(draft.is_open() && !draft.is_expired());
        assert_eq!(
            draft.handle(
                PickerIntent::SendOne {
                    round: 701,
                    key: key(KEY_A)
                },
                &stopping
            ),
            DraftOutcome::Refused {
                round: 701,
                reason: ConfirmRefusal::LifecycleNotRunning {
                    phase: LifecyclePhase::Stopping
                }
            }
        );
        assert_eq!(draft.bound_generation(), None);

        // Running without a concrete generation never becomes confirmable,
        // even if a synthetic sessions map still calls the key Connected.
        let malformed_running = snapshot_with(
            LifecyclePhase::Running,
            None,
            vec![(KEY_A, connected(&["usb"]))],
        );
        assert!(devices(&draft.refresh(&malformed_running)).is_empty());
        assert_eq!(draft.bound_generation(), None);
        assert!(draft.is_open() && !draft.is_expired());
        assert_eq!(
            draft.handle(
                PickerIntent::SendOne {
                    round: 701,
                    key: key(KEY_A)
                },
                &malformed_running
            ),
            DraftOutcome::Refused {
                round: 701,
                reason: ConfirmRefusal::DraftNotBound { generation: None }
            }
        );
        assert_eq!(
            draft.handle(
                PickerIntent::Toggle {
                    round: 701,
                    key: key(KEY_A)
                },
                &malformed_running
            ),
            DraftOutcome::ChoiceNotOffered {
                round: 701,
                key: key(KEY_A)
            }
        );
        assert_eq!(
            draft.handle(PickerIntent::Retry { round: 701 }, &malformed_running),
            DraftOutcome::Retry { round: 701 }
        );
        assert!(draft.is_open() && !draft.is_confirmed() && draft.chosen_keys().is_empty());
        assert_eq!(draft.bound_generation(), None);

        // The first Running snapshot carrying Some(id), observed through
        // refresh, binds the draft early and only then projects live rows.
        let first = running_with_generation(
            9,
            vec![
                (KEY_A, connected(&["usb", "wifi"])),
                (KEY_B, connected(&["usb"])),
            ],
        );
        let display = draft.refresh(&first);
        assert_eq!(draft.bound_generation(), Some(9));
        assert!(draft.is_open() && !draft.is_expired() && !draft.is_confirmed());
        assert_eq!(
            device_keys(&display),
            vec![KEY_A],
            "exact hint still limits rows"
        );
        assert_eq!(devices(&display)[0].status, "已连接 · 2 条通道");
        assert!(
            draft.chosen_keys().is_empty(),
            "binding never selects or confirms"
        );

        let outcome = draft.handle(
            PickerIntent::SendOne {
                round: 701,
                key: key(KEY_A),
            },
            &first,
        );
        let confirmed = confirmed_draft(&outcome);
        assert_eq!(confirmed.round(), 701);
        assert_eq!(confirmed.generation(), 9);
        assert_eq!(confirmed.key(), &key(KEY_A));
        assert_eq!(confirmed.paths(), &[synthetic("wait.bin")]);
    }

    #[test]
    fn first_running_generation_seen_through_retry_or_direct_click_binds_before_confirm() {
        let stopped = stopped_lifecycle();
        let running_eleven = running_with_generation(
            11,
            vec![(KEY_A, connected(&["usb"])), (KEY_B, connected(&["wifi"]))],
        );

        // Retry on the first Running snapshot binds early but never confirms.
        let mut via_retry =
            PilotSendDraft::stage(702, vec![synthetic("retry-first.bin")], None, &stopped)
                .expect("unbound stage");
        assert_eq!(via_retry.bound_generation(), None);
        assert_eq!(
            via_retry.handle(PickerIntent::Retry { round: 702 }, &running_eleven),
            DraftOutcome::Retry { round: 702 }
        );
        assert_eq!(via_retry.bound_generation(), Some(11));
        assert!(via_retry.is_open() && !via_retry.is_confirmed() && !via_retry.is_expired());
        assert_eq!(device_keys(via_retry.snapshot()), vec![KEY_A, KEY_B]);
        assert!(via_retry.chosen_keys().is_empty(), "Retry never selects");

        // An explicit SendOne whose snapshot is the very first Running with a
        // generation binds at early observation, then validates that exact
        // Connected key and records generation 11 as evidence.
        let mut via_click =
            PilotSendDraft::stage(703, vec![synthetic("click-first.bin")], None, &stopped)
                .expect("unbound stage");
        let outcome = via_click.handle(
            PickerIntent::SendOne {
                round: 703,
                key: key(KEY_B),
            },
            &running_eleven,
        );
        let confirmed = confirmed_draft(&outcome);
        assert_eq!(confirmed.round(), 703);
        assert_eq!(confirmed.generation(), 11);
        assert_eq!(confirmed.key(), &key(KEY_B));
        assert_eq!(via_click.bound_generation(), Some(11));
        assert!(via_click.is_confirmed() && !via_click.is_expired());

        // A non-Connected key binds on first Running too, but is refused and
        // leaves the draft open, now bound to that generation only.
        let mut refused =
            PilotSendDraft::stage(704, vec![synthetic("not-yet.bin")], None, &stopped)
                .expect("unbound stage");
        let waiting =
            running_with_generation(11, vec![(KEY_A, EngineState::Retrying("offline".into()))]);
        assert_eq!(
            refused.handle(
                PickerIntent::SendOne {
                    round: 704,
                    key: key(KEY_A),
                },
                &waiting,
            ),
            DraftOutcome::Refused {
                round: 704,
                reason: ConfirmRefusal::TargetNotConnected { key: key(KEY_A) }
            }
        );
        assert_eq!(refused.bound_generation(), Some(11));
        assert!(refused.is_open() && !refused.is_confirmed() && !refused.is_expired());
    }

    #[test]
    fn same_session_key_in_next_generation_requires_a_fresh_draft_to_confirm() {
        let gen7 = running_with_generation(7, vec![(KEY_A, connected(&["usb", "wifi"]))]);
        let gen8_same_key = running_with_generation(8, vec![(KEY_A, connected(&["usb", "wifi"]))]);
        let mut old = PilotSendDraft::stage(720, vec![synthetic("old.bin")], Some(KEY_A), &gen7)
            .expect("stage gen7");
        assert_eq!(old.bound_generation(), Some(7));

        let expired = old.handle(
            PickerIntent::SendOne {
                round: 720,
                key: key(KEY_A),
            },
            &gen8_same_key,
        );
        assert_eq!(
            expired,
            DraftOutcome::Expired {
                round: 720,
                bound_generation: 7
            }
        );
        assert!(expired.confirmed().is_none());
        assert!(old.is_expired() && !old.is_open() && !old.is_confirmed());
        assert!(
            devices(old.snapshot()).is_empty(),
            "the same Connected key in generation 8 is not offered to the old draft"
        );
        assert_eq!(old.bound_generation(), Some(7));
        assert_eq!(
            old.handle(PickerIntent::Retry { round: 720 }, &gen8_same_key),
            DraftOutcome::Expired {
                round: 720,
                bound_generation: 7
            }
        );
        assert!(old
            .handle(PickerIntent::Retry { round: 720 }, &gen8_same_key)
            .confirmed()
            .is_none());
        assert_eq!(
            old.handle(
                PickerIntent::Toggle {
                    round: 720,
                    key: key(KEY_A)
                },
                &gen8_same_key
            ),
            DraftOutcome::Expired {
                round: 720,
                bound_generation: 7
            }
        );
        assert!(old.chosen_keys().is_empty());

        // Only a new staging round explicitly bound to generation 8 may confirm.
        let mut fresh = PilotSendDraft::stage(
            721,
            vec![synthetic("fresh.bin")],
            Some(KEY_A),
            &gen8_same_key,
        )
        .expect("stage gen8");
        assert_eq!(fresh.bound_generation(), Some(8));
        let outcome = fresh.handle(
            PickerIntent::SendOne {
                round: 721,
                key: key(KEY_A),
            },
            &gen8_same_key,
        );
        let confirmed = confirmed_draft(&outcome);
        assert_eq!(confirmed.generation(), 8);
        assert_eq!(confirmed.round(), 721);
        assert_eq!(confirmed.paths(), &[synthetic("fresh.bin")]);
        assert_eq!(
            old.handle(
                PickerIntent::SendOne {
                    round: 720,
                    key: key(KEY_A)
                },
                &gen8_same_key
            ),
            DraftOutcome::Expired {
                round: 720,
                bound_generation: 7
            }
        );
    }

    #[test]
    fn bound_draft_expires_on_stopping_stopped_or_different_or_missing_generation_at_every_entry() {
        let live_seven = running(vec![
            (KEY_A, connected(&["usb", "wifi"])),
            (KEY_B, connected(&["usb"])),
        ]);
        assert_eq!(live_seven.generation, Some(7));
        let stale_sessions = vec![
            (KEY_A, connected(&["usb", "wifi"])),
            (KEY_B, connected(&["usb"])),
        ];
        let loss_cases: Vec<(&str, LifecycleSnapshot)> = vec![
            (
                "stopping-same-id",
                snapshot_with(LifecyclePhase::Stopping, Some(7), stale_sessions.clone()),
            ),
            (
                "stopping-no-id",
                snapshot_with(LifecyclePhase::Stopping, None, stale_sessions.clone()),
            ),
            (
                "stopped-no-id",
                snapshot_with(LifecyclePhase::Stopped, None, stale_sessions.clone()),
            ),
            (
                "stopped-same-id-synthetic",
                snapshot_with(LifecyclePhase::Stopped, Some(7), stale_sessions.clone()),
            ),
            (
                "running-without-id",
                snapshot_with(LifecyclePhase::Running, None, stale_sessions.clone()),
            ),
            (
                "running-next-generation-same-keys",
                snapshot_with(LifecyclePhase::Running, Some(8), stale_sessions.clone()),
            ),
        ];
        let expired_message = "接收服务已停止或重启，该发送草稿已失效，请重新选择（未入队）";

        // Entry 1: refresh observes the loss first and clears the display.
        for (name, loss) in &loss_cases {
            let mut draft = PilotSendDraft::stage(
                710,
                vec![synthetic("loss-a.bin"), synthetic("loss-b.bin")],
                None,
                &live_seven,
            )
            .expect("stage live");
            assert_eq!(draft.bound_generation(), Some(7));
            assert_eq!(device_keys(draft.snapshot()), vec![KEY_A, KEY_B]);
            let after = draft.refresh(loss);
            assert!(devices(&after).is_empty(), "{name}: expiry hides every row");
            assert_eq!(after.round, 710);
            assert_eq!(after.summary, "2 个文件");
            assert!(
                draft.is_expired()
                    && !draft.is_open()
                    && !draft.is_confirmed()
                    && !draft.is_dismissed(),
                "{name}"
            );
            assert_eq!(
                draft.bound_generation(),
                Some(7),
                "{name}: original binding retained as inert evidence"
            );
            assert_eq!(
                draft.paths(),
                &[synthetic("loss-a.bin"), synthetic("loss-b.bin")],
                "{name}: paths retained as data"
            );
            let outcome = draft.handle(
                PickerIntent::SendOne {
                    round: 710,
                    key: key(KEY_A),
                },
                loss,
            );
            assert_eq!(
                outcome,
                DraftOutcome::Expired {
                    round: 710,
                    bound_generation: 7
                },
                "{name}"
            );
            assert_eq!(outcome.message(), expired_message);
            assert!(!draft.is_confirmed() && draft.is_expired());

            // Generation 8 Connected with the very same keys cannot be
            // confirmed or even displayed as selectable for the old draft.
            let gen_eight = running_with_generation(8, stale_sessions.clone());
            assert!(
                devices(&draft.refresh(&gen_eight)).is_empty(),
                "{name}: no rows for a new generation"
            );
            assert_eq!(draft.bound_generation(), Some(7), "{name}: never rebound");
            for later in [
                PickerIntent::SendOne {
                    round: 710,
                    key: key(KEY_A),
                },
                PickerIntent::SendSelected {
                    round: 710,
                    keys: vec![key(KEY_A)],
                },
                PickerIntent::Toggle {
                    round: 710,
                    key: key(KEY_A),
                },
                PickerIntent::Retry { round: 710 },
                PickerIntent::Cancel { round: 710 },
            ] {
                assert_eq!(
                    draft.handle(later, &gen_eight),
                    DraftOutcome::Expired {
                        round: 710,
                        bound_generation: 7
                    },
                    "{name}: expired draft ignores every later intent"
                );
            }
            assert!(
                draft.chosen_keys().is_empty(),
                "{name}: expiry never records a choice"
            );
            assert!(
                !draft.is_open() && !draft.is_confirmed() && !draft.is_dismissed(),
                "{name}"
            );
            // Even if a snapshot claiming the original id 7 Running appears
            // again, expiry stays sticky and the display stays empty.
            assert!(
                devices(&draft.refresh(&live_seven)).is_empty(),
                "{name}: original id cannot revive the draft"
            );
            assert_eq!(
                draft.handle(
                    PickerIntent::SendOne {
                        round: 710,
                        key: key(KEY_A),
                    },
                    &live_seven,
                ),
                DraftOutcome::Expired {
                    round: 710,
                    bound_generation: 7
                },
                "{name}"
            );
            assert_eq!(draft.bound_generation(), Some(7));
        }

        // Entry 2: handle itself first observes the loss. Binding/expiry is
        // checked before any intent-specific logic, so no intent is applied.
        let intents: Vec<(&str, PickerIntent)> = vec![
            (
                "toggle",
                PickerIntent::Toggle {
                    round: 711,
                    key: key(KEY_A),
                },
            ),
            ("retry", PickerIntent::Retry { round: 711 }),
            ("cancel-send", PickerIntent::CancelSend { round: 711 }),
            ("cancel", PickerIntent::Cancel { round: 711 }),
            ("close", PickerIntent::Close { round: 711 }),
            (
                "send-one",
                PickerIntent::SendOne {
                    round: 711,
                    key: key(KEY_A),
                },
            ),
            (
                "send-selected-one",
                PickerIntent::SendSelected {
                    round: 711,
                    keys: vec![key(KEY_A)],
                },
            ),
            (
                "send-selected-multi",
                PickerIntent::SendSelected {
                    round: 711,
                    keys: vec![key(KEY_A), key(KEY_B)],
                },
            ),
            (
                "send-selected-empty",
                PickerIntent::SendSelected {
                    round: 711,
                    keys: Vec::new(),
                },
            ),
        ];
        for (name, loss) in &loss_cases {
            for (intent_name, intent) in &intents {
                let mut draft = PilotSendDraft::stage(
                    711,
                    vec![synthetic("first-observed.bin")],
                    None,
                    &live_seven,
                )
                .expect("stage live");
                // An optional choice exists before expiry; it must remain
                // inert bookkeeping and the expired Toggle must not change it.
                assert!(matches!(
                    draft.handle(
                        PickerIntent::Toggle {
                            round: 711,
                            key: key(KEY_A),
                        },
                        &live_seven,
                    ),
                    DraftOutcome::ChoiceChanged { selected: true, .. }
                ));
                let outcome = draft.handle(intent.clone(), loss);
                assert_eq!(
                    outcome,
                    DraftOutcome::Expired {
                        round: 711,
                        bound_generation: 7
                    },
                    "{name}/{intent_name}"
                );
                assert_eq!(outcome.message(), expired_message);
                assert!(outcome.confirmed().is_none());
                assert!(
                    draft.is_expired()
                        && !draft.is_open()
                        && !draft.is_confirmed()
                        && !draft.is_dismissed(),
                    "{name}/{intent_name}"
                );
                assert_eq!(draft.bound_generation(), Some(7));
                assert_eq!(
                    draft.chosen_keys(),
                    &[key(KEY_A)],
                    "{name}/{intent_name}: no intent was applied during expiry"
                );
                assert!(
                    devices(draft.snapshot()).is_empty(),
                    "{name}/{intent_name}: display cleared before intent logic"
                );

                // Same key Connected in generation 8 still cannot confirm.
                let next_generation = running_with_generation(8, stale_sessions.clone());
                for later in [
                    intent.clone(),
                    PickerIntent::SendOne {
                        round: 711,
                        key: key(KEY_A),
                    },
                ] {
                    assert_eq!(
                        draft.handle(later, &next_generation),
                        DraftOutcome::Expired {
                            round: 711,
                            bound_generation: 7
                        },
                        "{name}/{intent_name}"
                    );
                }
                assert!(!draft.is_open() && !draft.is_confirmed() && draft.is_expired());
                assert_eq!(draft.bound_generation(), Some(7));
            }
        }
    }

    #[test]
    fn duplicate_identical_pathbuf_values_are_rejected_without_claiming_alias_resolution() {
        let lifecycle = running_with_generation(7, vec![(KEY_A, connected(&["usb"]))]);
        let dup = synthetic("dup.bin");
        let other = synthetic("other.bin");
        let err = PilotSendDraft::stage(
            730,
            vec![dup.clone(), other.clone(), dup.clone()],
            None,
            &lifecycle,
        )
        .unwrap_err();
        assert_eq!(
            err,
            DraftReject::DuplicatePath {
                index: 2,
                first_index: 0,
                path: dup.clone(),
            }
        );
        let message = err.message();
        assert!(message.contains("第 1 项与第 3 项相同"), "{message}");
        let dup_text = dup.display().to_string();
        assert!(message.contains(dup_text.as_str()), "{message}");

        // The first duplicate in delivery order is reported with the earliest
        // matching index, even when later entries also repeat.
        let second = synthetic("second.bin");
        assert_eq!(
            PilotSendDraft::stage(
                731,
                vec![dup.clone(), second.clone(), second.clone(), dup.clone()],
                None,
                &lifecycle,
            )
            .unwrap_err(),
            DraftReject::DuplicatePath {
                index: 2,
                first_index: 1,
                path: second.clone(),
            }
        );
        assert_eq!(
            PilotSendDraft::stage(732, vec![dup.clone(), dup.clone()], None, &lifecycle)
                .unwrap_err(),
            DraftReject::DuplicatePath {
                index: 1,
                first_index: 0,
                path: dup.clone(),
            }
        );
        // Purely lexical admission: it also rejects when staged while stopped.
        assert_eq!(
            PilotSendDraft::stage(
                733,
                vec![dup.clone(), dup.clone()],
                None,
                &stopped_lifecycle(),
            )
            .unwrap_err(),
            DraftReject::DuplicatePath {
                index: 1,
                first_index: 0,
                path: dup.clone(),
            }
        );
        // Earlier path/admission checks still win for their own index.
        assert_eq!(
            PilotSendDraft::stage_with_admission(
                734,
                vec![dup.clone(), dup.clone()],
                None,
                &lifecycle,
                |_| false,
            )
            .unwrap_err(),
            DraftReject::UnadmittedPath {
                index: 0,
                path: dup.clone(),
            }
        );

        // Only identical PathBuf values are duplicates. Lexically different
        // spellings are kept verbatim: no canonicalization, case folding,
        // short-name expansion or symlink/junction alias resolution is done
        // or claimed here.
        let direct = synthetic("alias-check.bin");
        let parent_detour = PathBuf::from(r"C:\hfx-synthetic-fixtures\nested\..\alias-check.bin");
        let copy_suffix = synthetic("alias-check (1).bin");
        let draft = PilotSendDraft::stage(
            735,
            vec![direct.clone(), parent_detour.clone(), copy_suffix.clone()],
            None,
            &lifecycle,
        )
        .expect("lexically distinct PathBuf values are not aliases");
        assert_eq!(draft.paths(), &[direct, parent_detour, copy_suffix]);
        assert!(draft.is_open());
    }
}
