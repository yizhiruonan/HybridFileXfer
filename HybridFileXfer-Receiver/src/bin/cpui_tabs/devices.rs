//! CPUI「设备」页：迁移自锁定的 Slint 快照 ui/app.slint（设备页 1356–1718 行）。
//!
//! 这一页只画 `DevicesModel` 并返回一次用户意图 `DevicesAction`。它不读取
//! 引擎、配置或 trusted.json，不解析 / 校验限速数字，不写盘，也不删信任记录。
//! 宿主每个 tick 把引擎快照喂给 `DevicesModel::sync_devices`，把信任库快照
//! 和「同名的旧身份」指纹喂给 `DevicesModel::set_trusted` /
//! `DevicesModel::set_cleanup_candidates`；点击后的结果提示由宿主通过
//! `DevicesModel::set_trust_notice` 写回。
//!
//! 与基准逐项对应的界面事实：
//! * 已连接的设备卡：标题「已连接的设备」+「N 台」、1px 分隔线、零设备时的两句
//!   空态提示（卡片撑满页面可用高度，提示在中间）；有设备时一行两张卡，每张
//!   68px 高、圆角 10、底色 HfxTheme.page-2，卡内是名字 / 「状态  ·  速率」/
//!   「限速 [输入框] MB/s」。只有 Connected 的卡片能编辑限速；其它状态的输入框
//!   禁用并显示占位符「—」。卡片下面可选地显示宿主给的通道总览。
//! * 已信任的设备卡：标题 +「N 台」、分隔线、空态一句提示、逐条记录（名字、
//!   指纹前 8 位、上次见到的绝对时间、「移除」按钮）；同名多身份时在记录下面
//!   补一行 10px 琥珀色小字。列表高度由 `DevicesModel::trust_list_height`
//!   按基准口径（32 行高 + 4 行距 + 同名行 13，夹在 68..=200）算出。
//! * 同名清理是两步：点「清理同名旧记录」只进入待确认态并把「准备删除… /
//!   保留…」清单摆出来（54px 滚动区 + 原生样式「取消」「确认清理」）；点
//!   「确认清理」只返回 `DevicesAction::ConfirmCleanup`，真正删哪几条、写盘
//!   成功与否仍由宿主决定。取消或确认只收起源视图里的待确认态。
//!
//! 草稿与身份：
//! * 设备的身份是完整会话键（ADB 串号 / ip:port），不是显示名、下标或前 8 位。
//!   草稿、已编辑标记、焦点控件键都按完整键保存；tick 重排、改名、改速率、
//!   改状态不会把草稿挪给另一台，也不会覆盖用户编辑过还没提交的文本。
//! * 只有真的编辑过（输入控件报告 changed）才置「已编辑」。回车或失焦只提交
//!   这个标记为真的、且当前仍是 Connected 的草稿；宿主刷新下来的生效值只写进
//!   没被编辑的草稿。提交只返回 `DevicesAction::DeviceLimitChanged`，由宿主
//!   宽容解析、钳位、落盘并把规范化后的值再喂回来，视图不做校验。
//! * 切离设备页时视图不再被绘制，CPUI 不会补发失焦。基准 Slint 里手动补提交的
//!   changed tab 只针对设置页的电脑总限速；单设备限速框没有换页提交。为了严格
//!   继承这一语义，宿主切离设备页时调用 `DevicesModel::leave_main_tab`（即
//!   `discard_device_limit_edits`）：它只清掉未提交草稿、把输入框恢复到宿主最新
//!   正式值，不产生任何意图。另给一个显式可选开关 `flush_device_limit_edits`：
//!   需要「打完字直接换页也不丢」时宿主可改用它；它只提交已编辑且仍 Connected
//!   的草稿，提交一次就清标记，之后真正的失焦不会再交第二遍。show 本身两者都
//!   不调用。

use std::collections::VecDeque;

use cpui::{Align, Color, CursorIcon, Style, Theme, Ui};

/// Slint HfxTheme 的浅色填充强调色（system accent 关闭时的默认值）。
const DEFAULT_ACCENT: Color = Color::hex(0x005FB8);

/// 基准 EngineState 在设备卡上的五种状态；只有 `DeviceState::Connected`
/// 渲染可编辑的逐台限速框。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeviceState {
    Connected,
    Waiting,
    Retrying,
    Blocked,
    Stopped,
}

impl DeviceState {
    /// 卡片第二行与速率之间的「状态」文案（app.slint 的 DeviceRow.state）。
    pub(super) const fn label(self) -> &'static str {
        match self {
            DeviceState::Connected => "已连接",
            DeviceState::Waiting => "等待连接",
            DeviceState::Retrying => "重试中",
            DeviceState::Blocked => "未配对",
            DeviceState::Stopped => "已停止",
        }
    }

    /// 只有真正 Connected 的行允许编辑逐台限速（等待/重试/未配对/已停止只读）。
    pub(super) const fn is_connected(self) -> bool {
        matches!(self, DeviceState::Connected)
    }
}

/// 宿主每个 tick 提供的一台设备的展示快照（app.slint 的 DeviceRow 在本页
/// 用到的字段）。`key` 必须是完整会话键，且在快照里唯一；`limit_text` 是
/// 宿主当前生效的逐台限速文本（已规范化，如 "0" / "1200"），对非 Connected
/// 的行不显示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DeviceRow {
    pub key: String,
    pub name: String,
    pub state: DeviceState,
    pub rate: String,
    pub limit_text: String,
}

impl DeviceRow {
    pub(super) fn new(
        key: impl Into<String>,
        name: impl Into<String>,
        state: DeviceState,
        rate: impl Into<String>,
        limit_text: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            name: name.into(),
            state,
            rate: rate.into(),
            limit_text: limit_text.into(),
        }
    }

    /// 卡片第二行原文：state + "  ·  " + rate（两个空格夹一个中点）。
    pub(super) fn status_line(&self) -> String {
        format!("{}  ·  {}", self.state.label(), self.rate)
    }
}

/// 一条已信任记录（app.slint 的 TrustedRow + 完整身份）。
///
/// `fingerprint` 是完整身份（移除意图原样带回宿主），`hint`/`seen` 是宿主已经
/// 格式化好的展示文本（指纹前 8 位、绝对时间）。同名多身份的小字不在这里传，
/// 由本模块按 `name` 的重复数算出，避免宿主漏填。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TrustedRecord {
    pub fingerprint: String,
    pub name: String,
    pub hint: String,
    pub seen: String,
}

impl TrustedRecord {
    pub(super) fn new(
        fingerprint: impl Into<String>,
        name: impl Into<String>,
        hint: impl Into<String>,
        seen: impl Into<String>,
    ) -> Self {
        Self {
            fingerprint: fingerprint.into(),
            name: name.into(),
            hint: hint.into(),
            seen: seen.into(),
        }
    }
}

/// 视图交给宿主的用户意图；视图自己从不落盘、不删记录、不校验限速。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DevicesAction {
    /// 用户在已连接的设备卡上编辑并提交了限速草稿（回车 / 失焦 / 显式 flush）。
    /// `key` 是完整会话键，`text` 是输入框原文（可能为空串或非法文本），
    /// 宿主负责宽容解析、钳到 0..=1000、保存并喂回规范化后的生效值。
    DeviceLimitChanged { key: String, text: String },
    /// 用户点了某条已信任记录的「移除」。`fingerprint` 是完整身份，不是下标；
    /// 是否真的删除、结果提示什么，都由宿主处理后再刷新列表。
    RemoveTrusted { fingerprint: String },
    /// 用户已在清单里看过要删的同名旧身份并点了「确认清理」。宿主应重新读取
    /// 信任库、按自己的规则确认哪些是旧身份、删除并写盘，再把结果通过
    /// `DevicesModel::set_trusted` / `DevicesModel::set_trust_notice` 写回。
    ConfirmCleanup,
}

/// 一台设备在视图里的槽位：宿主快照 + 逐台草稿状态。
#[derive(Clone, Debug)]
struct DeviceSlot {
    row: DeviceRow,
    /// 输入框里显示的文本。干净时跟宿主给的 `limit_text` 同步；被用户编辑
    /// 且还没提交时保留用户原文，tick 刷新不覆盖。
    draft: String,
    /// 用户真的编辑过这份草稿、还没提交（Slint 的 edited-by-user）。
    edited: bool,
}

impl DeviceSlot {
    fn fresh(row: DeviceRow) -> Self {
        let draft = if row.state.is_connected() {
            row.limit_text.clone()
        } else {
            String::new()
        };
        Self {
            row,
            draft,
            edited: false,
        }
    }

    /// tick 刷新：换成宿主最新的展示快照。已编辑的草稿原样保留（即使宿主
    /// 同时改了这台机器的生效值，或这台暂时不在 Connected）；没被编辑过的
    /// 草稿跟随宿主值（非 Connected 时清空，只显示禁用占位符）。
    fn refresh(&mut self, row: DeviceRow) {
        self.row = row;
        if self.row.state.is_connected() {
            if !self.edited {
                self.draft.clone_from(&self.row.limit_text);
            }
        } else if !self.edited {
            self.draft.clear();
        }
    }

    /// 清掉未提交编辑，恢复宿主最新正式值（非 Connected 清空只露占位符）。
    fn discard(&mut self) {
        self.edited = false;
        if self.row.state.is_connected() {
            self.draft.clone_from(&self.row.limit_text);
        } else {
            self.draft.clear();
        }
    }
}

/// 点「清理同名旧记录」时拍下的清单快照；显示期间不被 tick 刷新改写，直到
/// 用户确认或取消。真正要删的记录仍由宿主在确认后重新判定。
#[derive(Clone, Debug, PartialEq, Eq)]
struct CleanupConfirmation {
    text: String,
}

/// 设备与信任页的纯视图模型。
#[derive(Clone, Debug)]
pub(super) struct DevicesModel {
    /// 宿主注入的明暗（Slint HfxTheme.dark）。默认浅色。
    pub dark: bool,
    /// 宿主注入的强调色（Slint HfxTheme.accent 的生效值）。默认 #005FB8。
    pub accent: Color,
    /// 信任列表下方那句结果提示（app.slint 的 trust-notice）。宿主在移除 /
    /// 清理成功或失败后写入；进入清理确认或取消清理时视图按基准清空它。
    pub trust_notice: String,
    /// 有设备时卡片底部的通道总览（app.slint 的 status-sub-full，如
    /// "通道：USB_ADB, wlan0#1"）。空串或光秃秃的 "通道：" 不显示。
    pub channel_summary: String,
    devices: Vec<DeviceSlot>,
    trusted: Vec<TrustedRecord>,
    /// 宿主判定为「同名旧身份」的完整指纹。视图只用来算待确认清单和是否
    /// 露出入口，绝不据此自己删记录。
    cleanup_candidates: Vec<String>,
    cleanup_pending: Option<CleanupConfirmation>,
    /// 同一帧里可能有多个意图（例如失焦提交限速的同时点了确认清理），而
    /// show 只能返回一个；多余的按发生顺序排队，下一次 show 返回。
    actions: VecDeque<DevicesAction>,
}

impl Default for DevicesModel {
    fn default() -> Self {
        Self::new()
    }
}

impl DevicesModel {
    pub(super) fn new() -> Self {
        Self {
            dark: false,
            accent: DEFAULT_ACCENT,
            trust_notice: String::new(),
            channel_summary: String::new(),
            devices: Vec::new(),
            trusted: Vec::new(),
            cleanup_candidates: Vec::new(),
            cleanup_pending: None,
            actions: VecDeque::new(),
        }
    }

    /// 一次设置宿主注入的两个色调；也可以直接写 `dark` / `accent` 字段。
    pub(super) fn set_theme(&mut self, dark: bool, accent: Color) {
        self.dark = dark;
        self.accent = accent;
    }

    // ---------------- 设备快照与逐台限速草稿 ----------------

    /// 用宿主最新的设备快照刷新展示数据。按完整会话键匹配旧槽位：
    /// 重排 / 改名 / 改速率 / 改状态 / 改生效值都不动已编辑的草稿；干净
    /// 草稿跟随宿主生效值。快照里消失的设备连同草稿一起丢弃；重复键只取
    /// 第一条。此函数从不产生意图，也不做任何校验或持久化。
    pub(super) fn sync_devices<I>(&mut self, rows: I)
    where
        I: IntoIterator<Item = DeviceRow>,
    {
        let mut old: Vec<Option<DeviceSlot>> = self.devices.drain(..).map(Some).collect();
        let mut next: Vec<DeviceSlot> = Vec::new();
        for row in rows {
            if next.iter().any(|slot| slot.row.key == row.key) {
                continue;
            }
            let existing = old
                .iter()
                .position(|slot| slot.as_ref().is_some_and(|s| s.row.key == row.key));
            let slot = match existing {
                Some(index) => {
                    let mut slot = old[index].take().expect("checked by position above");
                    slot.refresh(row);
                    slot
                }
                None => DeviceSlot::fresh(row),
            };
            next.push(slot);
        }
        self.devices = next;
    }

    /// 视图在输入框报告 changed 时调用：只有当前 Connected 的行才置「已编辑」。
    /// 返回是否受理。
    pub(super) fn note_limit_edit(&mut self, key: &str) -> bool {
        if let Some(slot) = self.devices.iter_mut().find(|slot| slot.row.key == key) {
            if slot.row.state.is_connected() {
                slot.edited = true;
                return true;
            }
        }
        false
    }

    /// 提交一台设备已编辑的草稿（回车 / 失焦）。没有编辑过、设备不是
    /// Connected、或键不存在都返回 None（绝不把宿主同步来的值或占位当草稿
    /// 交回去）。成功时清「已编辑」标记并返回意图，草稿文本保留到宿主刷新。
    pub(super) fn commit_limit(&mut self, key: &str) -> Option<DevicesAction> {
        let slot = self.devices.iter_mut().find(|slot| slot.row.key == key)?;
        if !slot.row.state.is_connected() || !slot.edited {
            return None;
        }
        slot.edited = false;
        Some(DevicesAction::DeviceLimitChanged {
            key: key.to_owned(),
            text: slot.draft.clone(),
        })
    }

    /// 切离设备页时严格继承基准语义的默认动作：纯丢弃所有未提交草稿。每台
    /// Connected 设备的输入框恢复成宿主最近一次给的正式生效值，非 Connected
    /// 的草稿清空（只露占位符「—」），清掉全部「已编辑」标记；不产生任何
    /// 意图，不改信任列表 / 提示 / 待确认态，也不碰排队中的其它意图。
    pub(super) fn discard_device_limit_edits(&mut self) {
        for slot in &mut self.devices {
            slot.discard();
        }
    }

    /// `discard_device_limit_edits` 的同义入口：主窗切离「设备」页那帧调用。
    pub(super) fn leave_main_tab(&mut self) {
        self.discard_device_limit_edits();
    }

    /// 切离设备页时的可选提交（不默认调用）：把所有「已编辑且仍 Connected」
    /// 的草稿各提交一次（按当前行顺序），清掉它们的已编辑标记；未编辑的、
    /// 非 Connected 的（包括暂时断开时被保留隐藏的草稿）都不在此列。宿主
    /// 不调用它、改调 `leave_main_tab` 就保持基准 Slint「换页销毁不补发失焦、
    /// 未提交草稿不落盘」的行为。
    pub(super) fn flush_device_limit_edits(&mut self) -> Vec<DevicesAction> {
        let mut actions = Vec::new();
        for slot in &mut self.devices {
            if slot.edited && slot.row.state.is_connected() {
                slot.edited = false;
                actions.push(DevicesAction::DeviceLimitChanged {
                    key: slot.row.key.clone(),
                    text: slot.draft.clone(),
                });
            }
        }
        actions
    }

    /// 当前设备卡数量（一行两张）。
    pub(super) fn device_count(&self) -> usize {
        self.devices.len()
    }

    /// 还没被 show 交出去的排队意图；宿主切页或停止绘制前可取走。
    pub(super) fn drain_pending_actions(&mut self) -> Vec<DevicesAction> {
        self.actions.drain(..).collect()
    }

    // ---------------- 已信任记录与同名清理 ----------------

    /// 宿主刷新已信任记录列表。不触碰待确认清单（待确认期间另有快照）；
    /// 也不改提示，提示由宿主通过 `Self::set_trust_notice` 明确写入。
    pub(super) fn set_trusted(&mut self, records: Vec<TrustedRecord>) {
        self.trusted = records;
    }

    /// 宿主告知哪些完整指纹是「同名旧身份」（TrustStore::same_name_stale
    /// 的结果）。本模块只根据它露出入口和生成确认清单，不做挑选规则。
    pub(super) fn set_cleanup_candidates(&mut self, stale_fingerprints: Vec<String>) {
        self.cleanup_candidates = stale_fingerprints;
    }

    /// 记录数与旧身份清单一次刷新。
    pub(super) fn sync_trusted(
        &mut self,
        records: Vec<TrustedRecord>,
        stale_fingerprints: Vec<String>,
    ) {
        self.set_trusted(records);
        self.set_cleanup_candidates(stale_fingerprints);
    }

    /// 宿主写入 / 清除信任列表下方的结果提示。
    pub(super) fn set_trust_notice(&mut self, notice: impl Into<String>) {
        self.trust_notice = notice.into();
    }

    /// 宿主写入 / 清除设备卡底部的通道总览。
    pub(super) fn set_channel_summary(&mut self, summary: impl Into<String>) {
        self.channel_summary = summary.into();
    }

    pub(super) fn trusted_count(&self) -> usize {
        self.trusted.len()
    }

    fn dup_count_for_name(&self, name: &str) -> usize {
        self.trusted
            .iter()
            .filter(|record| record.name.as_str() == name)
            .count()
    }

    /// 某条记录下面那行小字：同名多于一个身份时按基准原文给出，否则 None。
    fn dup_label(&self, index: usize) -> Option<String> {
        let record = self.trusted.get(index)?;
        let count = self.dup_count_for_name(record.name.as_str());
        if count > 1 {
            Some(format!(
                "同名 {} 个身份（点「清理同名旧记录」可删旧的那条）",
                count
            ))
        } else {
            None
        }
    }

    /// 信任列表的显示高度，与基准 trust_list_height 同一口径：起始 4，
    /// 每条 +32 行高 +4 行距，同名小字行再 +13；夹在 68..=200。
    pub(super) fn trust_list_height(&self) -> f32 {
        const ROW_H: f32 = 32.0;
        const ROW_GAP: f32 = 4.0;
        const DUP_LINE_H: f32 = 13.0;
        let mut height = ROW_GAP;
        for record in &self.trusted {
            height += ROW_H + ROW_GAP;
            if self.dup_count_for_name(record.name.as_str()) > 1 {
                height += DUP_LINE_H;
            }
        }
        height.clamp(68.0, 200.0)
    }

    /// 基准页面高度公式（仅设备页这一支，用于把空态 / 少量设备时的设备卡
    /// 撑到与 Slint 相同的页面高度）。不含窗口外壳；宿主窗口尺寸另有公式。
    fn baseline_page_height(&self) -> f32 {
        const BASE_PAGE: f32 = 146.0;
        const TRUST_CARD: f32 = 161.0;
        let rows = self.devices.len().div_ceil(2) as f32;
        let device_growth = if rows == 0.0 {
            0.0
        } else {
            (55.0 + rows * 68.0 + (rows - 1.0) * 6.0 + 21.0 - BASE_PAGE).max(0.0)
        };
        let trust_growth = self.trust_list_height() - 68.0;
        let cleanup_growth = if self.cleanup_pending.is_some() {
            98.0
        } else {
            0.0
        };
        let notice_growth = if self.trust_notice.is_empty() {
            0.0
        } else {
            26.0
        };
        BASE_PAGE + device_growth + TRUST_CARD + trust_growth + cleanup_growth + notice_growth
    }

    fn has_cleanup_targets(&self) -> bool {
        self.cleanup_candidates.iter().any(|fingerprint| {
            self.trusted
                .iter()
                .any(|record| record.fingerprint.as_str() == fingerprint.as_str())
        })
    }

    /// 是否露出「清理同名旧记录」入口：宿主给出的旧身份里至少一条仍在当前
    /// 列表里，且当前不在待确认态。
    pub(super) fn cleanup_available(&self) -> bool {
        self.cleanup_pending.is_none() && self.has_cleanup_targets()
    }

    pub(super) fn cleanup_pending(&self) -> bool {
        self.cleanup_pending.is_some()
    }

    /// 待确认态里那份清单原文；不在待确认态时为空串。
    pub(super) fn cleanup_text(&self) -> &str {
        self.cleanup_pending
            .as_ref()
            .map_or("", |confirmation| confirmation.text.as_str())
    }

    /// 按宿主给的旧身份清单生成基准原文的确认清单：先逐条列出要删的
    /// 「名字 指纹前8位（上次见到 绝对时间）」，再一行列出同名的保留项。
    /// 只在当前信任列表里找得到的旧身份参与；重复的候选指纹只算一次。
    fn build_cleanup_confirmation(&self) -> Option<CleanupConfirmation> {
        let mut stale: Vec<&TrustedRecord> = Vec::new();
        for fingerprint in &self.cleanup_candidates {
            if stale
                .iter()
                .any(|record| record.fingerprint.as_str() == fingerprint.as_str())
            {
                continue;
            }
            if let Some(record) = self
                .trusted
                .iter()
                .find(|record| record.fingerprint.as_str() == fingerprint.as_str())
            {
                stale.push(record);
            }
        }
        if stale.is_empty() {
            return None;
        }
        let mut lines = Vec::with_capacity(stale.len() + 2);
        lines.push(format!(
            "准备删除 {} 条同名旧身份（每组只保留最近用过的那条）：",
            stale.len()
        ));
        for record in &stale {
            lines.push(format!(
                "· {} {}（上次见到 {}）",
                record.name, record.hint, record.seen
            ));
        }
        let keep: Vec<String> = self
            .trusted
            .iter()
            .filter(|record| {
                stale
                    .iter()
                    .any(|stale_record| stale_record.name.as_str() == record.name.as_str())
            })
            .filter(|record| {
                !stale.iter().any(|stale_record| {
                    stale_record.fingerprint.as_str() == record.fingerprint.as_str()
                })
            })
            .map(|record| format!("{} {}", record.name, record.hint))
            .collect();
        if !keep.is_empty() {
            lines.push(format!("保留：{}", keep.join("、")));
        }
        Some(CleanupConfirmation {
            text: lines.join("\n"),
        })
    }

    /// 第一段：点「清理同名旧记录」。只进入待确认态、拍下清单、按基准清空
    /// 提示；不产生意图、不删任何东西。已有待确认清单或没有可用旧身份时
    /// 返回 false 且不改状态。
    pub(super) fn begin_cleanup(&mut self) -> bool {
        if self.cleanup_pending.is_some() {
            return false;
        }
        let Some(confirmation) = self.build_cleanup_confirmation() else {
            return false;
        };
        self.cleanup_pending = Some(confirmation);
        self.trust_notice.clear();
        true
    }

    /// 第二段：点「确认清理」。收起待确认态并只发出宿主意图；不在这里删
    /// 信任记录、不改提示（成功或失败的结果由宿主处理后写回）。
    pub(super) fn confirm_cleanup(&mut self) -> Option<DevicesAction> {
        self.cleanup_pending
            .take()
            .map(|_| DevicesAction::ConfirmCleanup)
    }

    /// 待确认态里点「取消」：收起确认清单并按基准清空提示；不发任何意图。
    pub(super) fn cancel_cleanup(&mut self) -> bool {
        if self.cleanup_pending.take().is_some() {
            self.trust_notice.clear();
            true
        } else {
            false
        }
    }

    /// 某条已信任记录的「移除」意图；只认当前列表里存在的完整指纹，且不
    /// 从视图列表里先删掉它（等宿主真正保存成功后刷新）。
    pub(super) fn request_remove_trusted(&mut self, fingerprint: &str) -> Option<DevicesAction> {
        self.trusted
            .iter()
            .any(|record| record.fingerprint.as_str() == fingerprint)
            .then(|| DevicesAction::RemoveTrusted {
                fingerprint: fingerprint.to_owned(),
            })
    }
}

// ============================================================================
// 视图：全部颜色从注入的 dark 派生，基准 HfxTheme 的明暗两列逐项搬过来。
// ============================================================================

fn pick(dark: bool, light: u32, dark_color: u32) -> Color {
    Color::hex(if dark { dark_color } else { light })
}

#[derive(Clone, Copy)]
struct Palette {
    page: Color,
    text: Color,
    text_2: Color,
    text_3: Color,
    surface: Color,
    surface_alt: Color,
    page_2: Color,
    border: Color,
    border_strong: Color,
    divider_soft: Color,
    hover_surface: Color,
    warning: Color,
    dlg_btn_border: Color,
    dlg_btn_fill: Color,
    dlg_btn_fill_hover: Color,
    dlg_text: Color,
}

impl Palette {
    fn new(dark: bool) -> Self {
        Self {
            page: pick(dark, 0xF3F3F3, 0x202020),
            text: pick(dark, 0x1A1A1A, 0xFFFFFF),
            text_2: pick(dark, 0x5F5F5F, 0xCFCFCF),
            text_3: pick(dark, 0x8A8A8A, 0x9B9B9B),
            surface: pick(dark, 0xFBFBFB, 0x2B2B2B),
            surface_alt: pick(dark, 0xF9F9F9, 0x282828),
            page_2: pick(dark, 0xF9F9F9, 0x282828),
            border: pick(dark, 0xECECEC, 0x262626),
            border_strong: pick(dark, 0xE4E4E4, 0x3A3A3A),
            divider_soft: pick(dark, 0xECECEC, 0x262626),
            hover_surface: pick(dark, 0xEEEEEE, 0x2E2E2E),
            warning: pick(dark, 0x9D5D00, 0xFCE100),
            dlg_btn_border: pick(dark, 0xD0D0D0, 0x3A3A3A),
            dlg_btn_fill: pick(dark, 0xFDFDFD, 0x2B2B2B),
            dlg_btn_fill_hover: pick(dark, 0xF5F5F5, 0x323232),
            dlg_text: pick(dark, 0x000000, 0xFFFFFF),
        }
    }
}

/// CPUI 自带输入框（逐台限速框）用的 scoped 主题：明暗与强调色只取自模型，
/// 其余令牌与 shell / HfxTheme 对齐，不读系统。
fn device_theme(dark: bool, accent: Color) -> Theme {
    let p = Palette::new(dark);
    let mut theme = if dark { Theme::dark() } else { Theme::light() }.with_accent(accent);
    theme.background = p.page;
    theme.foreground = p.text;
    theme.surface = p.surface;
    theme.muted = p.hover_surface;
    theme.muted_foreground = p.text_2;
    theme.border = p.border;
    theme.border_strong = p.border_strong;
    theme.secondary = p.surface;
    theme.secondary_foreground = p.text;
    theme.ring = accent.alpha(0.35);
    theme.radius = 4.0;
    theme.radius_sm = 3.0;
    theme.radius_lg = 10.0;
    theme.font_size = 13.0;
    theme.font_size_sm = 11.0;
    theme.font_size_heading = 17.0;
    theme.control_height = 32.0;
    theme.motion = 0.1;
    theme
}

/// Slint Card：HfxTheme.surface、圆角 10、1px 描边、blur 8 / y 2 的阴影。
fn card_style(p: &Palette) -> Style {
    Style::column()
        .w_fill()
        .bg(p.surface)
        .rounded(10.0)
        .border(1.0, p.border)
        .shadow(8.0, 2.0, Color::hex(0x101828).alpha(16.0 / 255.0))
}

/// 1px HfxTheme.divider-soft 分隔线。
fn divider(ui: &mut Ui<'_>, p: &Palette) {
    ui.container(Style::row().w_fill().h(1.0).bg(p.divider_soft))
        .children(|_| {});
}

/// DeviceCardHeading + 右侧「N 台」（零个时不显示计数）。
fn card_heading(ui: &mut Ui<'_>, p: &Palette, title: &str, count: usize) {
    ui.container(Style::row().w_fill().h(22.0).gap(8.0).items_center())
        .children(|ui| {
            ui.text(title)
                .text_size(12.0)
                .font_bold()
                .text_color(p.text);
            ui.spacer();
            if count > 0 {
                ui.text(format_args!("{count} 台"))
                    .text_size(11.0)
                    .text_color(p.text_3);
            }
        });
}

/// app.slint 的 AskButton：32 高、圆角 4、1px HfxTheme.border-strong-2 描边、
/// surface-alt 底、hover-surface 悬停、13px 常规 text。调用点可覆盖宽高
/// （「移除」是 64x26，「清理同名旧记录」是 128x32）。与 Slint 的 TouchArea
/// 一样只响应指针，不占 Tab 焦点。
fn ask_button(ui: &mut Ui<'_>, p: &Palette, label: &str, width: f32, height: f32) -> bool {
    let hover = p.hover_surface;
    let style = Style::row()
        .w(width)
        .h(height)
        .rounded(4.0)
        .border(1.0, p.border_strong)
        .bg(p.surface_alt)
        .items_center()
        .justify_center();
    let (_, response) = ui
        .container(style)
        .hover(move |s| s.bg(hover))
        .children_with_response(|ui| {
            ui.text(label)
                .text_size(13.0)
                .font_normal()
                .text_color(p.text);
        });
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    response.clicked()
}

/// app.slint 的 NativeButton（清理确认里的「取消」「确认清理」）：26 高、
/// 圆角 5、1px HfxTheme.dlg-btn-border 外框、内缩 1px 的 dlg-btn-fill 填充
/// （悬停 dlg-btn-fill-hover）、12px 常规 dlg-text 居中。非默认按钮，不画
/// 强调色焦点环。
fn native_button(ui: &mut Ui<'_>, p: &Palette, label: &str, width: f32) -> bool {
    let hover = p.dlg_btn_fill_hover;
    let style = Style::row()
        .w(width)
        .h(26.0)
        .rounded(5.0)
        .border(1.0, p.dlg_btn_border)
        .bg(p.dlg_btn_fill)
        .items_center()
        .justify_center();
    let (_, response) = ui
        .container(style)
        .hover(move |s| s.bg(hover))
        .children_with_response(|ui| {
            ui.text(label)
                .text_size(12.0)
                .font_normal()
                .text_color(p.dlg_text);
        });
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    response.clicked()
}

/// 已连接的设备卡：Heading + 分隔线 + 空态或两列 68px 小卡 + 可选通道总览。
/// 外层设备页使用 alignment:start；多出来的空间留在两张卡片下方。
fn devices_card(
    ui: &mut Ui<'_>,
    model: &mut DevicesModel,
    p: &Palette,
    emitted: &mut Vec<DevicesAction>,
) {
    let count = model.device_count();
    let card = card_style(p);
    let contents = Style::column()
        .w_fill()
        .pl(14.0)
        .pr(14.0)
        .pt(10.0)
        .pb(10.0)
        .gap(6.0);
    // In the settled 520×408 empty reference the first card occupies 93
    // logical px even though the surrounding Slint window is much taller.
    let (card, contents) = if count == 0 {
        (card.h(93.0), contents.h_fill())
    } else {
        (card, contents)
    };
    ui.container(card).children(|ui| {
        ui.container(contents).children(|ui| {
            card_heading(ui, p, "已连接的设备", count);
            divider(ui, p);

            if count == 0 {
                // 零设备：给一句「怎么才会有」，在撑满的卡片里垂直居中。
                ui.container(Style::column().w_fill().h_fill().gap(4.0).justify_center())
                    .children(|ui| {
                        ui.text("还没有设备连接")
                            .text_size(12.0)
                            .text_color(p.text_2)
                            .w_fill()
                            .text_align(Align::Center);
                        ui.text("点「开始接收」后，手机连上来就会出现在这里")
                            .text_size(11.0)
                            .text_color(p.text_3)
                            .w_fill()
                            .text_align(Align::Center);
                    });
                return;
            }

            ui.container(Style::column().w_fill().gap(6.0))
                .children(|ui| {
                    let mut start = 0usize;
                    while start < count {
                        ui.container(Style::row().w_fill().gap(6.0)).children(|ui| {
                            for offset in 0..2 {
                                let index = start + offset;
                                if index < count {
                                    device_card(ui, model, index, p, emitted);
                                } else {
                                    // 单数最后一行的透明占位：右半张卡留空。
                                    ui.container(Style::row().w_fill().h(68.0)).children(|_| {});
                                }
                            }
                        });
                        start += 2;
                    }
                    if !model.channel_summary.is_empty() && model.channel_summary != "通道：" {
                        ui.text(model.channel_summary.as_str())
                            .text_size(11.0)
                            .text_color(p.text_3)
                            .truncate()
                            .w_fill();
                    }
                });
        });
    });
}

/// 一张 68px 的设备小卡：名字 / 状态行 / 限速行。控件键和草稿都按完整
/// 会话键定位，因此 tick 重排时输入焦点与草稿仍跟着同一台设备。
fn device_card(
    ui: &mut Ui<'_>,
    model: &mut DevicesModel,
    index: usize,
    p: &Palette,
    emitted: &mut Vec<DevicesAction>,
) {
    let key = model.devices[index].row.key.clone();
    ui.key(("device", key.as_str()), |ui| {
        let slot = &mut model.devices[index];
        let connected = slot.row.state.is_connected();
        let mut edited_now = false;
        let mut submitted_now = false;
        let mut lost_focus_now = false;

        ui.container(
            Style::column()
                .w_fill()
                .h(68.0)
                .rounded(10.0)
                .bg(p.page_2)
                .pl(10.0)
                .pr(10.0)
                .gap(2.0)
                .justify_center(),
        )
        .children(|ui| {
            ui.text(slot.row.name.as_str())
                .text_size(12.0)
                .font_semibold()
                .text_color(p.text)
                .truncate()
                .w_fill();
            ui.text(slot.row.status_line())
                .text_size(11.0)
                .text_color(p.text_2)
                .truncate()
                .w_fill();
            ui.container(Style::row().w_fill().gap(6.0).items_center())
                .children(|ui| {
                    ui.text("限速").text_size(11.0).text_color(p.text_3);
                    // 非 Connected：输入框禁用、内容为空只露占位符「—」；已编辑
                    // 但暂时断开的隐藏草稿不动，等它重新 Connected 再显示。
                    let mut hidden = String::new();
                    let buffer: &mut String = if connected {
                        &mut slot.draft
                    } else {
                        &mut hidden
                    };
                    let response = ui
                        .text_input(buffer)
                        .placeholder("—")
                        .w(52.0)
                        .disabled(!connected)
                        .response();
                    edited_now = response.changed();
                    submitted_now = response.submitted();
                    lost_focus_now = response.lost_focus();
                    ui.text("MB/s").text_size(11.0).text_color(p.text_3);
                });
        });

        if connected && edited_now {
            slot.edited = true;
        }
        // 回车与失焦同一帧只提交一次；没编辑过的框回车只按基准清焦点、不交出
        // 同步来的旧文本（Slint accepted 里先看 edited-by-user）。
        if submitted_now {
            ui.clear_focus();
            if let Some(action) = model.commit_limit(&key) {
                emitted.push(action);
            }
        } else if lost_focus_now {
            if let Some(action) = model.commit_limit(&key) {
                emitted.push(action);
            }
        }
    });
}

/// 已信任的设备卡：标题 + 分隔线 + 空态 / 滚动列表 + 提示 + 两段清理。
fn trusted_card(
    ui: &mut Ui<'_>,
    model: &mut DevicesModel,
    p: &Palette,
    emitted: &mut Vec<DevicesAction>,
) {
    let count = model.trusted_count();
    ui.container(card_style(p)).children(|ui| {
        ui.container(
            Style::column()
                .w_fill()
                .pl(14.0)
                .pr(14.0)
                .pt(10.0)
                .pb(10.0)
                .gap(6.0),
        )
        .children(|ui| {
            card_heading(ui, p, "已信任的设备", count);
            divider(ui, p);

            if count == 0 {
                ui.text("还没有已信任的设备。配过对的手机下次会出现在这里。")
                    .text_size(11.0)
                    .text_color(p.text_3)
                    .w_fill();
            } else {
                let list_height = model.trust_list_height();
                ui.scroll().w_fill().h(list_height).children(|ui| {
                    ui.container(Style::column().w_fill().gap(4.0))
                        .children(|ui| {
                            for index in 0..count {
                                let fingerprint = model.trusted[index].fingerprint.clone();
                                let dup = model.dup_label(index);
                                ui.key(("trusted", fingerprint.as_str()), |ui| {
                                    let record = &model.trusted[index];
                                    ui.container(Style::column().w_fill().gap(0.0)).children(
                                        |ui| {
                                            ui.container(
                                                Style::row()
                                                    .w_fill()
                                                    .h(32.0)
                                                    .gap(8.0)
                                                    .items_center(),
                                            )
                                            .children(
                                                |ui| {
                                                    ui.text(record.name.as_str())
                                                        .text_size(12.0)
                                                        .text_color(p.text_2)
                                                        .truncate()
                                                        .w_fill();
                                                    ui.text(record.hint.as_str())
                                                        .text_size(11.0)
                                                        .text_color(p.text_3);
                                                    ui.text(record.seen.as_str())
                                                        .text_size(11.0)
                                                        .text_color(p.text_3);
                                                    // 「移除」26 高，行高 32，上下各留 3px。
                                                    if ask_button(ui, p, "移除", 64.0, 26.0) {
                                                        emitted.push(
                                                            DevicesAction::RemoveTrusted {
                                                                fingerprint: fingerprint.clone(),
                                                            },
                                                        );
                                                    }
                                                },
                                            );
                                            if let Some(label) = dup.as_deref() {
                                                ui.text(label)
                                                    .text_size(10.0)
                                                    .text_color(p.warning)
                                                    .truncate()
                                                    .w_fill();
                                            }
                                        },
                                    );
                                });
                            }
                        });
                });
            }

            if !model.trust_notice.is_empty() {
                ui.text(model.trust_notice.as_str())
                    .text_size(11.0)
                    .text_color(p.text_2)
                    .w_fill();
            }

            if model.cleanup_pending() {
                // 待确认：把要删哪几条原文摆出来（固定 54px 滚动区，清单再长
                // 也不会把「确认清理」顶出窗口），再给取消 / 确认。
                let text = model.cleanup_text().to_owned();
                ui.container(Style::column().w_fill().gap(6.0))
                    .children(|ui| {
                        ui.scroll().w_fill().h(54.0).children(|ui| {
                            ui.text(text.as_str())
                                .text_size(11.0)
                                .text_color(p.text_2)
                                .w_fill();
                        });
                        ui.container(Style::row().w_fill().h(26.0).gap(8.0).items_center())
                            .children(|ui| {
                                ui.spacer();
                                let cancel = native_button(ui, p, "取消", 88.0);
                                let confirm = native_button(ui, p, "确认清理", 104.0);
                                if cancel {
                                    model.cancel_cleanup();
                                }
                                if confirm {
                                    if let Some(action) = model.confirm_cleanup() {
                                        emitted.push(action);
                                    }
                                }
                            });
                    });
            } else if model.cleanup_available() {
                // 入口只在宿主给出的旧身份非空且不在待确认态时出现。
                ui.container(Style::row().w_fill().h(32.0).gap(8.0).items_center())
                    .children(|ui| {
                        ui.spacer();
                        if ask_button(ui, p, "清理同名旧记录", 128.0, 32.0) {
                            let _ = model.begin_cleanup();
                        }
                    });
            }
        });
    });
}

/// 画出「设备」页并返回至多一个用户意图。外层布局照基准：整页纵向滚动、
/// 12px 内边距、两张卡间距 9px，内容最小高度取基准 page-h（设备卡在其中
/// 纵向撑满，信任卡贴在其下）。所有控件只改本模型的草稿 / 待确认视图状态，
/// 或把意图放进返回值交给宿主。
pub(super) fn show(ui: &mut Ui<'_>, model: &mut DevicesModel) -> Option<DevicesAction> {
    let dark = model.dark;
    let accent = model.accent;
    let palette = Palette::new(dark);
    let page_min_height = model.baseline_page_height();
    let mut emitted: Vec<DevicesAction> = Vec::new();

    ui.with_theme(device_theme(dark, accent), |ui| {
        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.container(Style::column().w_fill().p(12.0))
                .children(|ui| {
                    ui.container(Style::column().w_fill().gap(9.0).min_h(page_min_height))
                        .children(|ui| {
                            devices_card(ui, model, &palette, &mut emitted);
                            trusted_card(ui, model, &palette, &mut emitted);
                        });
                });
        });
    });

    model.actions.extend(emitted);
    if !model.actions.is_empty() {
        // 还有排队意图没交给宿主：保证下一帧还会被绘制。
        ui.request_repaint();
    }
    model.actions.pop_front()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: &str = "adb:R5CT1234ABC";
    const KEY_B: &str = "adb:R5CT1234XYZ";

    fn connected(key: &str, name: &str, limit: &str) -> DeviceRow {
        DeviceRow::new(key, name, DeviceState::Connected, "1.5 MB", limit)
    }

    fn slot<'a>(model: &'a DevicesModel, key: &str) -> &'a DeviceSlot {
        model
            .devices
            .iter()
            .find(|slot| slot.row.key == key)
            .expect("device slot exists")
    }

    fn slot_mut<'a>(model: &'a mut DevicesModel, key: &str) -> &'a mut DeviceSlot {
        model
            .devices
            .iter_mut()
            .find(|slot| slot.row.key == key)
            .expect("device slot exists")
    }

    fn value(action: &DevicesAction) -> (&str, &str) {
        match action {
            DevicesAction::DeviceLimitChanged { key, text } => (key.as_str(), text.as_str()),
            other => panic!("expected DeviceLimitChanged, got {other:?}"),
        }
    }

    #[test]
    fn defaults_are_light_accented_and_empty() {
        let mut model = DevicesModel::default();
        assert!(!model.dark);
        assert_eq!(model.accent, Color::hex(0x005FB8));
        assert_eq!(model.device_count(), 0);
        assert_eq!(model.trusted_count(), 0);
        assert_eq!(model.trust_notice, "");
        assert_eq!(model.channel_summary, "");
        assert!(!model.cleanup_pending());
        assert!(!model.cleanup_available());
        assert_eq!(model.cleanup_text(), "");
        assert_eq!(model.trust_list_height(), 68.0);
        assert_eq!(model.baseline_page_height(), 307.0);
        assert!(model.drain_pending_actions().is_empty());

        model.set_theme(true, Color::hex(0x4CC2FF));
        assert!(model.dark);
        assert_eq!(model.accent, Color::hex(0x4CC2FF));
    }

    #[test]
    fn state_labels_and_editable_rule_match_baseline() {
        let states = [
            (DeviceState::Connected, "已连接", true),
            (DeviceState::Waiting, "等待连接", false),
            (DeviceState::Retrying, "重试中", false),
            (DeviceState::Blocked, "未配对", false),
            (DeviceState::Stopped, "已停止", false),
        ];
        for (state, label, editable) in states {
            assert_eq!(state.label(), label);
            assert_eq!(state.is_connected(), editable);
        }
        let row = DeviceRow::new(
            KEY_A,
            "Xiaomi Pad 7 Pro",
            DeviceState::Waiting,
            "1.2 MB",
            "0",
        );
        assert_eq!(row.status_line(), "等待连接  ·  1.2 MB");
        let row = connected(KEY_A, "Xiaomi Pad 7 Pro", "0");
        assert_eq!(row.status_line(), "已连接  ·  1.5 MB");

        // 只有 Connected 行受理编辑；其它行即使有宿主的生效值也不显示、不提交。
        let mut model = DevicesModel::new();
        model.sync_devices([
            connected(KEY_A, "Pad", "20"),
            DeviceRow::new(KEY_B, "Phone", DeviceState::Waiting, "0 B", "7"),
        ]);
        assert_eq!(slot(&model, KEY_A).draft, "20");
        assert_eq!(slot(&model, KEY_B).draft, "");
        assert!(!model.note_limit_edit(KEY_B));
        assert!(!slot(&model, KEY_B).edited);
        assert!(model.note_limit_edit(KEY_A));
        assert!(slot(&model, KEY_A).edited);
        assert!(!model.note_limit_edit("adb:not-present"));
    }

    #[test]
    fn edited_drafts_follow_full_session_key_across_reorder_and_rename() {
        // 显示名相同、速率相同，只有完整会话键不同；还有两个前 8 位相同的 ADB 键。
        let mut model = DevicesModel::new();
        model.sync_devices([
            connected("192.168.3.117:5740", "Pixel 9", "0"),
            connected("192.168.3.123:5740", "Pixel 9", "10"),
            connected(KEY_A, "R5CT1234", "0"),
            connected(KEY_B, "R5CT1234", "0"),
        ]);
        slot_mut(&mut model, "192.168.3.117:5740").draft = "25".to_owned();
        assert!(model.note_limit_edit("192.168.3.117:5740"));
        slot_mut(&mut model, KEY_A).draft = "40".to_owned();
        assert!(model.note_limit_edit(KEY_A));

        // tick：倒序、全部改名、改速率和生效值；已编辑的两条草稿不得被覆盖或挪走。
        model.sync_devices([
            connected(KEY_B, "Renamed B", "77"),
            connected(KEY_A, "Renamed A", "88"),
            connected("192.168.3.123:5740", "Renamed 2", "99"),
            connected("192.168.3.117:5740", "Renamed 1", "66"),
        ]);
        assert_eq!(slot(&model, "192.168.3.117:5740").draft, "25");
        assert_eq!(slot(&model, "192.168.3.123:5740").draft, "99");
        assert_eq!(slot(&model, KEY_A).draft, "40");
        assert_eq!(slot(&model, KEY_B).draft, "77");
        assert_eq!(slot(&model, KEY_A).row.name, "Renamed A");
        assert!(slot(&model, KEY_A).edited);
        assert!(slot(&model, "192.168.3.117:5740").edited);
        assert!(!slot(&model, KEY_B).edited);
        assert!(!slot(&model, "192.168.3.123:5740").edited);

        // 提交拿到的键和文本都属于被编辑的那台，而不是现在占着同一个下标的别的设备。
        assert_eq!(model.commit_limit(KEY_B), None);
        assert_eq!(model.commit_limit("192.168.3.123:5740"), None);
        let action = model.commit_limit(KEY_A).expect("edited connected draft");
        assert_eq!(value(&action), (KEY_A, "40"));
        assert_eq!(model.commit_limit(KEY_A), None, "one edit submits once");
        let action = model
            .commit_limit("192.168.3.117:5740")
            .expect("edited draft");
        assert_eq!(value(&action), ("192.168.3.117:5740", "25"));
        assert_eq!(
            slot(&model, KEY_A).draft,
            "40",
            "draft stays until host refresh"
        );
    }

    #[test]
    fn only_real_edits_are_submitted_and_empty_text_is_a_real_edit() {
        let mut model = DevicesModel::new();
        model.sync_devices([connected(KEY_A, "Pad", "0")]);

        // 只获得焦点 / 按回车 / 宿主把生效值改掉：都不是用户编辑。
        assert_eq!(model.commit_limit(KEY_A), None);
        model.sync_devices([connected(KEY_A, "Pad", "30")]);
        assert_eq!(slot(&model, KEY_A).draft, "30");
        assert!(!slot(&model, KEY_A).edited);
        assert_eq!(model.commit_limit(KEY_A), None);
        assert!(model.flush_device_limit_edits().is_empty());

        // 用户把 30 全删空：空串也是明确编辑，必须原样交给宿主判断（空 = 不限速）。
        slot_mut(&mut model, KEY_A).draft.clear();
        assert!(model.note_limit_edit(KEY_A));
        let action = model.commit_limit(KEY_A).expect("empty edited draft");
        assert_eq!(value(&action), (KEY_A, ""));
        assert!(!slot(&model, KEY_A).edited);
        assert_eq!(
            model.commit_limit(KEY_A),
            None,
            "second Enter must not resubmit"
        );

        // 用户输入非法半截文本：视图不解析不拦截，原文交给宿主宽容处理。
        slot_mut(&mut model, KEY_A).draft = "12a".to_owned();
        assert!(model.note_limit_edit(KEY_A));
        let action = model.commit_limit(KEY_A).expect("raw text reaches host");
        assert_eq!(value(&action), (KEY_A, "12a"));
    }

    #[test]
    fn tick_keeps_dirty_drafts_and_clean_drafts_follow_host_values() {
        let mut model = DevicesModel::new();
        model.sync_devices([
            connected(KEY_A, "Pad", "10"),
            connected(KEY_B, "Phone", "20"),
        ]);
        slot_mut(&mut model, KEY_A).draft = "12".to_owned();
        assert!(model.note_limit_edit(KEY_A));

        // tick 把 A 的生效值钳成 100、B 的值改成 0，并在最前面插入新设备 C。
        model.sync_devices([
            connected("adb:NEW00001", "Newcomer", "0"),
            connected(KEY_A, "Pad", "100"),
            connected(KEY_B, "Phone", "0"),
        ]);
        assert_eq!(model.device_count(), 3);
        assert_eq!(
            slot(&model, KEY_A).draft,
            "12",
            "dirty draft not overwritten"
        );
        assert!(slot(&model, KEY_A).edited);
        assert_eq!(slot(&model, KEY_B).draft, "0", "clean draft follows host");
        assert_eq!(slot(&model, "adb:NEW00001").draft, "0");
        assert!(!slot(&model, "adb:NEW00001").edited);

        // 宿主在用户还编辑着时把 A 改成别的生效值：草稿仍保留，提交的是用户原文。
        model.sync_devices([
            connected(KEY_B, "Phone", "0"),
            connected(KEY_A, "Pad", "999"),
            connected("adb:NEW00001", "Newcomer", "0"),
        ]);
        assert_eq!(slot(&model, KEY_A).draft, "12");
        let action = model.commit_limit(KEY_A).expect("draft under same key");
        assert_eq!(value(&action), (KEY_A, "12"));

        // 宿主处理意图后把规范化值喂回：已不是草稿，干净文本跟宿主值走。
        model.sync_devices([
            connected(KEY_B, "Phone", "0"),
            connected(KEY_A, "Pad", "12"),
            connected("adb:NEW00001", "Newcomer", "0"),
        ]);
        assert_eq!(slot(&model, KEY_A).draft, "12");
        assert!(!slot(&model, KEY_A).edited);
        assert_eq!(model.commit_limit(KEY_A), None);

        // 宿主拒绝非法输入并喂回旧生效值：框恢复成生效值，不留下打错的字。
        slot_mut(&mut model, KEY_A).draft = "oops".to_owned();
        assert!(model.note_limit_edit(KEY_A));
        let action = model
            .commit_limit(KEY_A)
            .expect("raw invalid text goes out");
        assert_eq!(value(&action), (KEY_A, "oops"));
        model.sync_devices([connected(KEY_A, "Pad", "12")]);
        assert_eq!(slot(&model, KEY_A).draft, "12");
        assert!(!slot(&model, KEY_A).edited);
    }

    #[test]
    fn hidden_draft_survives_a_transient_non_connected_tick_but_cannot_commit() {
        let mut model = DevicesModel::new();
        model.sync_devices([connected(KEY_A, "Pad", "10")]);
        slot_mut(&mut model, KEY_A).draft = "55".to_owned();
        assert!(model.note_limit_edit(KEY_A));

        // 重试中：不可编辑，视图不画草稿；commit / flush 都不接受非 Connected。
        model.sync_devices([DeviceRow::new(
            KEY_A,
            "Pad",
            DeviceState::Retrying,
            "0 B",
            "10",
        )]);
        assert_eq!(slot(&model, KEY_A).draft, "55");
        assert!(slot(&model, KEY_A).edited);
        assert_eq!(model.commit_limit(KEY_A), None);
        assert!(model.flush_device_limit_edits().is_empty());
        assert!(
            slot(&model, KEY_A).edited,
            "non-connected draft stays parked, not submitted"
        );

        // 同一完整键重新连上：用户没提交的原文还在，仍可提交。
        model.sync_devices([connected(KEY_A, "Pad", "77")]);
        assert_eq!(slot(&model, KEY_A).draft, "55");
        let action = model.commit_limit(KEY_A).expect("connected again");
        assert_eq!(value(&action), (KEY_A, "55"));
    }

    #[test]
    fn leaving_devices_discards_drafts_to_latest_host_values_without_intent() {
        let mut model = DevicesModel::new();
        let (records, stale) = cleanup_store();
        model.sync_trusted(records, stale);
        model.set_trust_notice("保留的宿主提示");
        model.sync_devices([
            connected(KEY_A, "Pad", "10"),
            connected(KEY_B, "Phone", "20"),
            connected("adb:R5CT0000DOWN", "Watch", "30"),
        ]);
        slot_mut(&mut model, KEY_A).draft = "12".to_owned();
        assert!(model.note_limit_edit(KEY_A));
        assert!(model.note_limit_edit("adb:R5CT0000DOWN"));
        // 用户还在编辑时宿主刷新了正式生效值：Connected 的恢复目标是最新正式值。
        model.sync_devices([
            connected(KEY_A, "Pad", "100"),
            connected(KEY_B, "Phone", "20"),
            DeviceRow::new(
                "adb:R5CT0000DOWN",
                "Watch",
                DeviceState::Waiting,
                "0 B",
                "30",
            ),
        ]);
        assert!(slot(&model, KEY_A).edited);
        assert!(slot(&model, "adb:R5CT0000DOWN").edited);

        // 主窗切离设备页：只清草稿、恢复最新正式值；不发任何意图、不动信任页。
        model.leave_main_tab();
        assert_eq!(slot(&model, KEY_A).draft, "100");
        assert!(!slot(&model, KEY_A).edited);
        assert_eq!(slot(&model, KEY_B).draft, "20");
        assert_eq!(slot(&model, "adb:R5CT0000DOWN").draft, "");
        assert!(!slot(&model, "adb:R5CT0000DOWN").edited);
        assert!(model.flush_device_limit_edits().is_empty());
        assert_eq!(model.commit_limit(KEY_A), None);
        assert!(model.drain_pending_actions().is_empty());
        assert_eq!(model.trusted_count(), 5);
        assert_eq!(model.trust_notice, "保留的宿主提示");
        assert!(!model.cleanup_pending());

        // discard_device_limit_edits 是同义的纯接口；重复调用无副作用。
        slot_mut(&mut model, KEY_B).draft = "21".to_owned();
        assert!(model.note_limit_edit(KEY_B));
        model.discard_device_limit_edits();
        assert_eq!(slot(&model, KEY_B).draft, "20");
        assert!(!slot(&model, KEY_B).edited);
        model.discard_device_limit_edits();
        assert!(model.flush_device_limit_edits().is_empty());
    }

    #[test]
    fn flush_commits_only_edited_connected_drafts_once() {
        let mut model = DevicesModel::new();
        model.sync_devices([
            connected(KEY_A, "Pad", "0"),
            connected(KEY_B, "Phone", "0"),
            connected("adb:R5CT0000DOWN", "Watch", "0"),
            connected("adb:CLEAN00000", "Laptop", "0"),
        ]);
        slot_mut(&mut model, KEY_A).draft = "50".to_owned();
        assert!(model.note_limit_edit(KEY_A));
        slot_mut(&mut model, KEY_B).draft = "".to_owned();
        assert!(model.note_limit_edit(KEY_B));
        slot_mut(&mut model, "adb:R5CT0000DOWN").draft = "60".to_owned();
        assert!(model.note_limit_edit("adb:R5CT0000DOWN"));
        // 其中一台在离开页面前掉线：flush 不得把它的草稿当成 Connected 提交。
        model.sync_devices([
            connected(KEY_A, "Pad", "0"),
            DeviceRow::new(KEY_B, "Phone", DeviceState::Waiting, "0 B", "0"),
            connected("adb:R5CT0000DOWN", "Watch", "0"),
            connected("adb:CLEAN00000", "Laptop", "0"),
        ]);

        let actions = model.flush_device_limit_edits();
        assert_eq!(actions.len(), 2);
        assert_eq!(value(&actions[0]), (KEY_A, "50"));
        assert_eq!(value(&actions[1]), ("adb:R5CT0000DOWN", "60"));
        assert!(!slot(&model, KEY_A).edited);
        assert!(!slot(&model, "adb:R5CT0000DOWN").edited);
        assert!(
            slot(&model, KEY_B).edited,
            "non-connected draft was not consumed"
        );
        assert!(
            model.flush_device_limit_edits().is_empty(),
            "flush is at-most-once"
        );
        assert_eq!(
            model.commit_limit(KEY_A),
            None,
            "later lost_focus cannot resubmit"
        );
        assert_eq!(model.commit_limit("adb:R5CT0000DOWN"), None);
        assert_eq!(model.commit_limit("adb:CLEAN00000"), None);
    }

    #[test]
    fn duplicate_and_missing_device_snapshots_are_handled_by_key() {
        let mut model = DevicesModel::new();
        model.sync_devices([
            connected(KEY_A, "First", "1"),
            connected(KEY_A, "Duplicate", "2"),
            connected(KEY_B, "Second", "3"),
        ]);
        assert_eq!(model.device_count(), 2);
        assert_eq!(slot(&model, KEY_A).row.name, "First");
        assert_eq!(slot(&model, KEY_B).row.name, "Second");

        // 设备从快照消失：槽位连同未提交草稿被丢弃；之后同键回来是新槽位。
        slot_mut(&mut model, KEY_B).draft = "33".to_owned();
        assert!(model.note_limit_edit(KEY_B));
        model.sync_devices([connected(KEY_A, "First", "1")]);
        assert_eq!(model.device_count(), 1);
        assert_eq!(model.commit_limit(KEY_B), None);
        model.sync_devices([
            connected(KEY_A, "First", "1"),
            connected(KEY_B, "Second", "3"),
        ]);
        assert_eq!(slot(&model, KEY_B).draft, "3");
        assert!(!slot(&model, KEY_B).edited);
    }

    #[test]
    fn trusted_records_derive_dup_labels_and_bounded_list_height() {
        let mut model = DevicesModel::new();
        assert_eq!(model.dup_label(0), None);
        model.set_trusted(vec![
            TrustedRecord::new(
                "fp-pad-old-0001",
                "Xiaomi Pad 7 Pro",
                "b126182d",
                "2026-11-28 15:19",
            ),
            TrustedRecord::new("fp-phone-0002", "Pixel 9", "91a7c4d1", "2026-11-29 22:40"),
            TrustedRecord::new(
                "fp-pad-new-0003",
                "Xiaomi Pad 7 Pro",
                "a7a7c4d1",
                "2026-11-29 22:51",
            ),
        ]);
        assert_eq!(model.trusted_count(), 3);
        // 名字相同时每条都提示同名 N 个身份；不同名的那条没有小字。
        let label = "同名 2 个身份（点「清理同名旧记录」可删旧的那条）";
        assert_eq!(model.dup_label(0).as_deref(), Some(label));
        assert_eq!(model.dup_label(1), None);
        assert_eq!(model.dup_label(2).as_deref(), Some(label));
        assert_eq!(model.dup_label(3), None);
        // 4 + 3 * (32 + 4) + 2 * 13 = 138。
        assert_eq!(model.trust_list_height(), 138.0);

        model.set_trusted(
            (0..12)
                .map(|i| {
                    TrustedRecord::new(format!("fp-{i}"), "Same Name", "00000000", "2026-12-01")
                })
                .collect(),
        );
        // 4 + 12*36 + 12*13 = 592 -> 上限 200。
        assert_eq!(model.trust_list_height(), 200.0);

        model.set_trusted(Vec::new());
        assert_eq!(model.trust_list_height(), 68.0);
    }

    #[test]
    fn remove_is_only_an_intent_keyed_by_full_fingerprint() {
        let mut model = DevicesModel::new();
        model.set_trusted(vec![
            TrustedRecord::new(
                "full-fingerprint-b126182d-0001",
                "Pad",
                "b126182d",
                "2026-11-28 15:19",
            ),
            TrustedRecord::new(
                "full-fingerprint-a7a7c4d1-0002",
                "Pad",
                "a7a7c4d1",
                "2026-11-29 22:51",
            ),
        ]);
        assert_eq!(model.request_remove_trusted("unknown"), None);
        let action = model
            .request_remove_trusted("full-fingerprint-b126182d-0001")
            .expect("existing record");
        assert_eq!(
            action,
            DevicesAction::RemoveTrusted {
                fingerprint: "full-fingerprint-b126182d-0001".to_owned()
            }
        );
        // 视图不先删记录：等宿主真正保存后再刷新列表并写提示。
        assert_eq!(model.trusted_count(), 2);
        model.set_trust_notice("已移除「Pad」。手机那边仍需自己清掉这条记录。");
        assert_eq!(model.trusted_count(), 2);
    }

    fn cleanup_store() -> (Vec<TrustedRecord>, Vec<String>) {
        let records = vec![
            TrustedRecord::new("fp-pad-old", "Pad", "aaaa1111", "2026-11-28 15:19"),
            TrustedRecord::new("fp-pad-new", "Pad", "bbbb2222", "2026-11-29 22:51"),
            TrustedRecord::new("fp-phone-old", "Phone", "cccc3333", "2026-11-27 10:00"),
            TrustedRecord::new("fp-phone-new", "Phone", "dddd4444", "2026-11-30 11:00"),
            TrustedRecord::new("fp-laptop-single", "Laptop", "eeee5555", "2026-12-01 08:00"),
        ];
        let stale = vec!["fp-pad-old".to_owned(), "fp-phone-old".to_owned()];
        (records, stale)
    }

    #[test]
    fn same_name_cleanup_needs_two_steps_and_only_sends_a_host_intent() {
        let (records, stale) = cleanup_store();
        let mut model = DevicesModel::new();
        model.sync_trusted(records.clone(), stale.clone());
        assert_eq!(model.trusted_count(), 5);
        assert!(model.cleanup_available());
        assert!(!model.cleanup_pending());
        assert_eq!(model.cleanup_text(), "");
        // 仅设置候选不是确认，更不会删任何记录。
        assert_eq!(model.trusted_count(), 5);

        // 第一段：进入待确认，旧提示按基准清空；仍没有删除或对外意图。
        model.set_trust_notice("旧的提示");
        assert!(model.begin_cleanup());
        assert!(model.cleanup_pending());
        assert!(!model.cleanup_available(), "入口在待确认态隐藏");
        assert_eq!(model.trust_notice, "");
        assert_eq!(
            model.cleanup_text(),
            "准备删除 2 条同名旧身份（每组只保留最近用过的那条）：\n\
             · Pad aaaa1111（上次见到 2026-11-28 15:19）\n\
             · Phone cccc3333（上次见到 2026-11-27 10:00）\n\
             保留：Pad bbbb2222、Phone dddd4444"
        );
        assert_eq!(model.trusted_count(), 5);
        assert!(
            !model.begin_cleanup(),
            "second click on the entry is not a second step"
        );
        assert!(
            model.drain_pending_actions().is_empty(),
            "step one emits no intent"
        );

        // tick 的列表刷新不得改掉已经摆在用户面前的确认清单。
        model.set_trusted(records.clone());
        model.set_cleanup_candidates(stale.clone());
        assert!(model.cleanup_pending());
        assert!(model.cleanup_text().starts_with("准备删除 2 条同名旧身份"));

        // 第二段：确认只发宿主意图并收起确认；记录在宿主真正处理前原样还在。
        assert_eq!(model.confirm_cleanup(), Some(DevicesAction::ConfirmCleanup));
        assert!(!model.cleanup_pending());
        assert_eq!(model.cleanup_text(), "");
        assert_eq!(model.trusted_count(), 5);
        assert_eq!(model.confirm_cleanup(), None, "nothing pending anymore");
        // 宿主还没刷新前，旧候选仍在，入口会重新露出（宿主处理后候选变空）。
        assert!(model.cleanup_available());

        // 宿主成功后写回：删旧留新，清提示；同名小字和列表高度随之收缩。
        let remaining: Vec<TrustedRecord> = records
            .into_iter()
            .filter(|record| !stale.iter().any(|fp| fp == &record.fingerprint))
            .collect();
        model.sync_trusted(remaining, Vec::new());
        model.set_trust_notice("已删除 2 条同名旧身份。");
        assert_eq!(model.trusted_count(), 3);
        assert_eq!(model.trust_notice, "已删除 2 条同名旧身份。");
        for index in 0..model.trusted_count() {
            assert_eq!(model.dup_label(index), None);
        }
        // 4 + 3 * 36 = 112。
        assert_eq!(model.trust_list_height(), 112.0);
        assert!(!model.cleanup_available());
    }

    #[test]
    fn failed_cleanup_notice_keeps_records_and_can_be_retried() {
        let (records, stale) = cleanup_store();
        let mut model = DevicesModel::new();
        model.sync_trusted(records.clone(), stale.clone());
        assert!(model.begin_cleanup());
        assert_eq!(model.confirm_cleanup(), Some(DevicesAction::ConfirmCleanup));
        // 宿主写盘失败：记录还在、候选还在、只写失败提示；用户能再次打开确认。
        model.set_trust_notice("删除没写进 trusted.json，记录还在。");
        assert_eq!(model.trusted_count(), 5);
        assert_eq!(model.trust_notice, "删除没写进 trusted.json，记录还在。");
        assert!(model.cleanup_available());
        assert!(model.begin_cleanup());
        assert_eq!(
            model.trust_notice, "",
            "re-entering clears the previous notice"
        );
        assert!(model.cancel_cleanup());
    }

    #[test]
    fn cleanup_cancel_closes_confirmation_and_clears_notice_without_intent() {
        let (records, stale) = cleanup_store();
        let mut model = DevicesModel::new();
        model.sync_trusted(records, stale);
        assert!(!model.cancel_cleanup(), "nothing to cancel");
        assert!(model.begin_cleanup());
        model.set_trust_notice("待确认时宿主写进来的提示");
        assert!(model.cancel_cleanup());
        assert!(!model.cleanup_pending());
        assert_eq!(model.cleanup_text(), "");
        assert_eq!(model.trust_notice, "");
        assert_eq!(model.trusted_count(), 5);
        assert!(model.cleanup_available(), "entry returns after cancel");
        assert_eq!(model.confirm_cleanup(), None);
        assert!(model.drain_pending_actions().is_empty());

        // 没有旧身份（或候选只是不存在的指纹 / 已被宿主删掉）时没有入口，
        // 也不能凭空进入待确认。
        model.set_cleanup_candidates(vec!["missing".to_owned()]);
        assert!(!model.cleanup_available());
        assert!(!model.begin_cleanup());
        assert!(!model.cleanup_pending());
    }

    #[test]
    fn cleanup_confirmation_dedupes_candidates_and_omits_keep_when_none_survive() {
        let mut model = DevicesModel::new();
        model.set_trusted(vec![
            TrustedRecord::new("fp-1", "Pad", "aaaa1111", "2026-11-28 15:19"),
            TrustedRecord::new("fp-2", "Pad", "bbbb2222", "2026-11-29 22:51"),
        ]);
        model.set_cleanup_candidates(vec![
            "missing".to_owned(),
            "fp-1".to_owned(),
            "fp-1".to_owned(),
        ]);
        assert!(model.cleanup_available());
        assert!(model.begin_cleanup());
        assert_eq!(
            model.cleanup_text(),
            "准备删除 1 条同名旧身份（每组只保留最近用过的那条）：\n\
             · Pad aaaa1111（上次见到 2026-11-28 15:19）\n\
             保留：Pad bbbb2222"
        );

        // 换一组旧身份：fp-2 标旧时，同名的 fp-1 仍在列表里，保留行写的是
        // 没被标记的那条（不是固定取第一条）。
        model.cancel_cleanup();
        model.set_cleanup_candidates(vec!["fp-2".to_owned()]);
        assert!(model.begin_cleanup());
        assert_eq!(
            model.cleanup_text(),
            "准备删除 1 条同名旧身份（每组只保留最近用过的那条）：\n\
             · Pad bbbb2222（上次见到 2026-11-29 22:51）\n\
             保留：Pad aaaa1111"
        );

        // 宿主已把另一条同名记录也删掉、只剩被标旧的这一条时，没有保留行。
        model.cancel_cleanup();
        model.set_trusted(vec![TrustedRecord::new(
            "fp-2",
            "Pad",
            "bbbb2222",
            "2026-11-29 22:51",
        )]);
        assert!(model.begin_cleanup());
        assert_eq!(
            model.cleanup_text(),
            "准备删除 1 条同名旧身份（每组只保留最近用过的那条）：\n\
             · Pad bbbb2222（上次见到 2026-11-29 22:51）"
        );
    }

    #[test]
    fn page_height_and_host_fed_notice_and_channel_summary_follow_baseline() {
        let mut model = DevicesModel::new();
        model.sync_devices([connected(KEY_A, "Pad", "0")]);
        // 1 台：device_growth 仍为 0，页面高 = 146 + 161 = 307。
        assert_eq!(model.baseline_page_height(), 307.0);
        model.sync_devices([
            connected(KEY_A, "Pad", "0"),
            connected(KEY_B, "Phone", "0"),
            connected("adb:THIRD0000", "Watch", "0"),
        ]);
        // 3 台两行：growth = 55 + 2*68 + 1*6 + 21 - 146 = 72；页面高 379。
        assert_eq!(model.baseline_page_height(), 379.0);

        model.set_channel_summary("通道：USB_ADB, wlan0#1");
        assert_eq!(model.channel_summary, "通道：USB_ADB, wlan0#1");
        model.set_trust_notice("已移除「Old」。");
        assert_eq!(model.trust_notice, "已移除「Old」。");
        assert_eq!(model.baseline_page_height(), 379.0 + 26.0, "notice adds 26");

        let (records, stale) = cleanup_store();
        model.sync_trusted(records, stale);
        // 5 条记录含两条同名小字：4 + 5*36 + 2*13 = 210 -> 上限 200，列表增高 132；
        // 再叠上提示 26。
        assert_eq!(model.trust_list_height(), 200.0);
        assert_eq!(model.baseline_page_height(), 379.0 + 132.0 + 26.0);
        assert!(model.begin_cleanup());
        // 进入待确认：旧提示按基准清空（-26），待确认块 +98。
        assert_eq!(model.trust_notice, "");
        assert_eq!(model.baseline_page_height(), 379.0 + 132.0 + 98.0);
    }

    #[test]
    fn theme_keeps_injected_tone_and_baseline_controls() {
        let light = device_theme(false, Color::hex(0x005FB8));
        let dark = device_theme(true, Color::hex(0x4CC2FF));
        assert_eq!(light.accent, Color::hex(0x005FB8));
        assert_eq!(dark.accent, Color::hex(0x4CC2FF));
        assert_eq!(
            (light.control_height, light.radius, light.font_size),
            (32.0, 4.0, 13.0)
        );
        assert_eq!(light.background, Color::hex(0xF3F3F3));
        assert_eq!(dark.background, Color::hex(0x202020));
        assert_eq!(light.foreground, Color::hex(0x1A1A1A));
        assert_eq!(dark.foreground, Color::hex(0xFFFFFF));
        let palette = Palette::new(true);
        assert_eq!(palette.page_2, Color::hex(0x282828));
        assert_eq!(palette.warning, Color::hex(0xFCE100));
        let palette = Palette::new(false);
        assert_eq!(palette.page_2, Color::hex(0xF9F9F9));
        assert_eq!(palette.warning, Color::hex(0x9D5D00));
    }
}
