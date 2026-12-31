package top.weixiansen574.hybridfilexfer;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Locale;

/**
 * 传输通知的纯策略层（不碰 Android 类，离线单测直接驱动）。
 *
 * <p>这里只回答四件事：
 * <ul>
 *   <li>通知现在该显示哪条传输、标题/正文/进度是多少（{@link Frame}）；</li>
 *   <li>通知上该挂哪几颗操作按钮（{@link ActionKind}），任务级按钮和连接级按钮分开；</li>
 *   <li>这一帧到底要不要 {@code notify()}（{@link RefreshGate}：限频 + 去重，进度结束后立刻回落）；</li>
 *   <li>每个分享任务的子通知内容有没有变（{@link #taskChildSignature}）。</li>
 * </ul>
 *
 * <p><b>为什么要抽出来：</b>以前这些判断散在 ServerService 的 buildNotification /
 * refreshProgressNotification 里，而且只由 GlobalProgress 的 50ms ticker（顺手刷新 Compose
 * 悬浮窗的那条链）带着走。既不好离线验证，也让通知的生死绑在了前台浮窗那条链上。
 * 现在 ServerService 有自己的通知周期，所有“发不发、发什么”的决策都经过这里。
 */
final class TransferNotification {

    private TransferNotification() {
    }

    /** 进度帧的最小间隔：500ms 一帧（2Hz），远低于系统每包入队速率上限，也和旧版手感一致 */
    static final long PROGRESS_INTERVAL_MS = 500L;

    // ------------------------------------------------------------------
    // 格式化（原来在 GlobalProgress 里，挪到纯类后 GlobalProgress 保留同名委托）
    // ------------------------------------------------------------------

    static String formatSize(long bytes) {
        if (bytes <= 0) {
            return "0 B";
        }
        double kb = 1024.0;
        double b = bytes;
        if (b >= kb * kb * kb) {
            return String.format(Locale.US, "%.2f GB", b / (kb * kb * kb));
        }
        if (b >= kb * kb) {
            return String.format(Locale.US, "%.1f MB", b / (kb * kb));
        }
        if (b >= kb) {
            return String.format(Locale.US, "%.0f KB", b / kb);
        }
        return bytes + " B";
    }

    static String formatSpeed(double bytesPerSecond) {
        if (bytesPerSecond <= 0) {
            return "0 B/s";
        }
        return formatSize((long) bytesPerSecond) + "/s";
    }

    // ------------------------------------------------------------------
    // 通知上的操作按钮
    // ------------------------------------------------------------------

    /**
     * 通知按钮的动作种类。
     *
     * <p>任务级（{@code *_TASK}）作用在 SendTasks 的 taskId 上（分享面板 / 后台发送）；
     * 连接级（{@code *_CONNECTION}）作用在 HFXServer 的连接号上（传输页面的手动发送/接收、
     * 电脑推送自动拉取）。两条路以前只有前者有按钮，后者只有一颗「停止服务」——
     * 用户点了空白关掉进度浮窗后，通知栏里根本没有能暂停/取消这次传输的入口。
     */
    enum ActionKind {
        PAUSE_TASK("暂停"),
        RESUME_TASK("继续"),
        CANCEL_KEEP_TASK("取消（保留）"),
        CANCEL_DELETE_TASK("取消（删除）"),
        PAUSE_CONNECTION("暂停"),
        RESUME_CONNECTION("继续"),
        CANCEL_KEEP_CONNECTION("取消（保留）"),
        CANCEL_DELETE_CONNECTION("取消（删除）"),
        /** 文案由 ServerService 取字符串资源（notification_stop），这里不写死 */
        STOP_SERVICE(null);

        public final String label;

        ActionKind(String label) {
            this.label = label;
        }

        boolean isTaskScoped() {
            return this == PAUSE_TASK || this == RESUME_TASK
                    || this == CANCEL_KEEP_TASK || this == CANCEL_DELETE_TASK;
        }

        boolean isConnectionScoped() {
            return this == PAUSE_CONNECTION || this == RESUME_CONNECTION
                    || this == CANCEL_KEEP_CONNECTION || this == CANCEL_DELETE_CONNECTION;
        }
    }

    // ------------------------------------------------------------------
    // 当前要显示的那一条传输
    // ------------------------------------------------------------------

    /**
     * 一条传输的快照（不可变）。
     *
     * <p>taskId &gt; 0 = 分享发送任务；taskId &lt;= 0 且 connectionId &gt;= 0 = 连接级传输
     * （手动发送 / 手动接收 / 电脑推送自动拉取）。
     */
    static final class View {
        final int taskId;
        final int connectionId;
        final boolean sending;
        final String name;
        final long done;
        final long total;
        final long speed;
        final int taskCount;
        final String multiDetail;
        final boolean paused;

        private View(int taskId, int connectionId, boolean sending, String name,
                     long done, long total, long speed, int taskCount,
                     String multiDetail, boolean paused) {
            this.taskId = taskId;
            this.connectionId = connectionId;
            this.sending = sending;
            this.name = name == null ? "" : name;
            this.done = Math.max(0L, done);
            this.total = Math.max(0L, total);
            this.speed = Math.max(0L, speed);
            this.taskCount = Math.max(1, taskCount);
            this.multiDetail = multiDetail == null ? "" : multiDetail;
            this.paused = paused;
        }

        /** 单个分享发送任务 */
        static View task(int taskId, String name, long done, long total, long speed, boolean paused) {
            return new View(taskId, -1, true, name, done, total, speed, 1, "", paused);
        }

        /** 多个分享发送任务的合计视图；headTaskId = 队列头（按钮作用在它上面） */
        static View tasks(int headTaskId, long doneSum, long totalSum, long speedSum,
                          int taskCount, String multiDetail, boolean paused) {
            return new View(headTaskId, -1, true, "", doneSum, totalSum, speedSum,
                    taskCount, multiDetail, paused);
        }

        /** 连接级传输：手动发送/接收、电脑推送自动拉取（Live） */
        static View connection(int connectionId, boolean sending, String name,
                               long done, long total, long speed, boolean paused) {
            return new View(-1, connectionId, sending, name, done, total, speed, 1, "", paused);
        }

        boolean isTask() {
            return taskId > 0;
        }

        boolean isConnection() {
            return taskId <= 0 && connectionId >= 0;
        }

        int percent() {
            if (total <= 0L) {
                return 0;
            }
            if (done <= 0L) {
                return 0;
            }
            if (done >= total) {
                return 100;
            }
            return (int) Math.max(0L, Math.min(100L, done * 100L / total));
        }
    }

    /**
     * 点通知要落到哪里：有分享任务在传 → 它；连接级传输 → 主界面（-1，不再被队列里
     * 残留的已完成任务抢走）；没有进度可显示（准备/排队/刚收尾）→ 队列里最该看的任务面板。
     */
    static int resolveTargetTaskId(View view, int panelTargetTaskId) {
        if (view != null) {
            if (view.taskId > 0) {
                return view.taskId;
            }
            if (view.connectionId >= 0) {
                return -1;
            }
        }
        return panelTargetTaskId > 0 ? panelTargetTaskId : -1;
    }

    /** 这一帧该挂的动作按钮（顺序即通知卡片上的顺序，现代卡片收起时只放前 3 颗） */
    static List<ActionKind> actionsFor(View view, int panelTargetTaskId) {
        int target = resolveTargetTaskId(view, panelTargetTaskId);
        List<ActionKind> out = new ArrayList<>(3);
        if (target > 0) {
            if (view != null && view.taskId == target) {
                out.add(view.paused ? ActionKind.RESUME_TASK : ActionKind.PAUSE_TASK);
            }
            out.add(ActionKind.CANCEL_KEEP_TASK);
            out.add(ActionKind.CANCEL_DELETE_TASK);
        } else if (view != null && view.connectionId >= 0) {
            out.add(view.paused ? ActionKind.RESUME_CONNECTION : ActionKind.PAUSE_CONNECTION);
            out.add(ActionKind.CANCEL_KEEP_CONNECTION);
            out.add(ActionKind.CANCEL_DELETE_CONNECTION);
        } else {
            out.add(ActionKind.STOP_SERVICE);
        }
        return Collections.unmodifiableList(out);
    }

    // ------------------------------------------------------------------
    // 一帧通知的内容
    // ------------------------------------------------------------------

    /**
     * 一条通知卡片应有的全部内容（由 ServerService 套到 NotificationCompat.Builder 上）。
     * 内容和按钮都收进 {@link #signature()}，用来判断“这一帧和上次贴出去的是不是一样”。
     */
    static final class Frame {
        final boolean hasProgress;
        final int targetTaskId;
        /** 仅连接级动作需要：>=0 时连接按钮带这个连接号；任务按钮/停止为 -1 */
        final int connectionId;
        final boolean groupSummary;
        final List<ActionKind> actions;
        final String title;
        final String text;
        final String bigText;
        final int percent;
        final boolean paused;
        private final String signature;

        private Frame(boolean hasProgress, int targetTaskId, int connectionId, boolean groupSummary,
                      List<ActionKind> actions, String title, String text, String bigText,
                      int percent, boolean paused) {
            this.hasProgress = hasProgress;
            this.targetTaskId = targetTaskId;
            this.connectionId = connectionId;
            this.groupSummary = groupSummary;
            this.actions = Collections.unmodifiableList(new ArrayList<>(actions));
            this.title = title == null ? "" : title;
            this.text = text == null ? "" : text;
            this.bigText = bigText == null ? this.text : bigText;
            this.percent = Math.max(0, Math.min(100, percent));
            this.paused = paused;
            this.signature = buildSignature();
        }

        static Frame progress(View view, int panelTargetTaskId, String receivingBase,
                              boolean groupSummary) {
            if (view == null) {
                throw new IllegalArgumentException("view == null");
            }
            int target = resolveTargetTaskId(view, panelTargetTaskId);
            List<ActionKind> actions = actionsFor(view, target);
            int pct = view.percent();
            String title;
            if (view.taskCount > 1) {
                title = view.taskCount + " 个任务 · " + (view.paused ? "已暂停 · " : "") + pct + "%"
                        + (!view.paused && pct < 100 && view.speed > 0 ? " · " + formatSpeed(view.speed) : "");
            } else {
                String base = view.sending ? "正在发送文件"
                        : (receivingBase == null || receivingBase.isEmpty() ? "正在接收文件" : receivingBase);
                if (pct >= 100) {
                    title = base + " · 收尾中";
                } else if (view.paused) {
                    title = "已暂停 · " + pct + "%";
                } else {
                    title = base + " · " + pct + "%";
                }
            }
            StringBuilder detail = new StringBuilder();
            if (!view.name.isEmpty()) {
                detail.append(view.name).append(" · ");
            }
            detail.append(formatSize(Math.min(view.done, view.total)))
                    .append(" / ")
                    .append(formatSize(view.total));
            if (!view.paused && pct < 100 && view.speed > 0) {
                detail.append(" · ").append(formatSpeed(view.speed));
            }
            String text = detail.toString();
            String big = view.multiDetail.isEmpty() ? text : view.multiDetail;
            int connectionId = target <= 0 && view.connectionId >= 0 ? view.connectionId : -1;
            return new Frame(view.total > 0, target, connectionId, groupSummary, actions,
                    title, text, big, pct, view.paused);
        }

        static Frame idle(String title, String text, int panelTargetTaskId, boolean groupSummary) {
            int target = panelTargetTaskId > 0 ? panelTargetTaskId : -1;
            List<ActionKind> actions = actionsFor(null, panelTargetTaskId);
            return new Frame(false, target, -1, groupSummary, actions, title, text, text, 0, false);
        }

        String signature() {
            return signature;
        }

        private String buildSignature() {
            StringBuilder sb = new StringBuilder(160);
            sb.append(hasProgress ? 'P' : 'I').append('\u001f')
                    .append(targetTaskId).append('\u001f')
                    .append(connectionId).append('\u001f')
                    .append(groupSummary ? '1' : '0').append('\u001f')
                    .append(paused ? '1' : '0').append('\u001f')
                    .append(percent).append('\u001f');
            for (ActionKind kind : actions) {
                sb.append(kind.name()).append(',');
            }
            sb.append('\u001f').append(title)
                    .append('\u001f').append(text)
                    .append('\u001f').append(bigText);
            return sb.toString();
        }
    }

    // ------------------------------------------------------------------
    // 刷新闸门：什么时候真的 notify
    // ------------------------------------------------------------------

    /**
     * 进度通知的刷新闸门（纯状态机，时间由调用方传入，便于单测）。
     *
     * <p>规则：
     * <ul>
     *   <li>{@code force}（通知按钮、状态切换等）立刻放行；</li>
     *   <li>和上次真正贴出去的内容签名完全一样 → 不发（没变化就不打扰系统）；</li>
     *   <li>有进度：首次出现立刻发；之后最多每 {@link #PROGRESS_INTERVAL_MS} 一帧；</li>
     *   <li>没有进度（回落常驻文案）：内容变了就立刻发 —— 尤其是进度 → 空闲的那一下，
     *       必须马上把进度条/传输按钮撤掉，不能等门闩。</li>
     * </ul>
     *
     * <p><b>和旧实现的区别：</b>旧实现只看「上次发进度的时间」，传输结束后靠单独的
     * {@code progressShown} 旗子补一帧；没有“内容没变就不发”的去重。现在传完/取消后
     * 只要当前帧掉回空闲（签名不同）就必然放行一次，然后停住，不会重复刷屏。
     */
    static final class RefreshGate {
        private String lastSignature = "";
        private boolean lastHadProgress = false;
        private long lastPostedAt = 0L;

        boolean shouldPost(String signature, boolean hasProgress, long now, boolean force) {
            if (force) {
                return true;
            }
            String sig = signature == null ? "" : signature;
            if (sig.equals(lastSignature)) {
                return false;
            }
            if (!hasProgress) {
                // 空闲帧：内容变了（状态/落点/按钮/刚从进度回落）就发这一帧
                return true;
            }
            if (!lastHadProgress) {
                // 第一帧进度：立刻出现进度条，不延迟
                return true;
            }
            return now - lastPostedAt >= PROGRESS_INTERVAL_MS;
        }

        /** 真正 notify/startForeground 成功之后记下这一帧 */
        void record(String signature, boolean hasProgress, long now) {
            lastSignature = signature == null ? "" : signature;
            lastHadProgress = hasProgress;
            lastPostedAt = now;
        }

        void reset() {
            lastSignature = "";
            lastHadProgress = false;
            lastPostedAt = 0L;
        }

        boolean isProgressShown() {
            return lastHadProgress;
        }

        String lastSignature() {
            return lastSignature;
        }

        long lastPostedAt() {
            return lastPostedAt;
        }
    }

    // ------------------------------------------------------------------
    // 每任务子通知的内容签名
    // ------------------------------------------------------------------

    // ------------------------------------------------------------------
    // 点通知往哪里去（纯策略）
    // ------------------------------------------------------------------

    /** 主界面（常驻通知点击）用的 requestCode：和任务/连接段都错开 */
    static final int REQUEST_MAIN_APP = 0;
    /** 分享任务面板（ShareActivity，本来就是 Dialog 小窗）的 requestCode 起点 + taskId */
    static final int REQUEST_TASK_PANEL_BASE = 6400;
    /** 连接级紧凑进度窗的 requestCode 起点 + connectionId（与任务段/按钮段/停止按钮 1 错开） */
    static final int REQUEST_COMPACT_PROGRESS_BASE = 20000;

    /** 点传输通知后真正的落点类型 */
    enum ClickTargetKind {
        /** 分享任务：落到该任务自己的 ShareActivity 紧凑进度面板（不是主界面） */
        SHARE_TASK_PANEL,
        /** 连接级传输（手动发送/接收、←复制拉取、电脑推送自动拉取）：只弹紧凑进度窗 */
        COMPACT_PROGRESS,
        /** 没有任何传输/任务排队的空闲常驻通知：才回主界面 */
        MAIN_APP
    }

    /** 一次点击的落点计划（纯数据，Activity 类名/PendingIntent 由 ServerService 按 kind 映射） */
    static final class ClickTarget {
        final ClickTargetKind kind;
        /** 分享任务的 taskId；非任务落点为 -1 */
        final int taskId;
        /** 连接级传输的连接号；非连接级落点为 -1 */
        final int connectionId;
        final int requestCode;

        private ClickTarget(ClickTargetKind kind, int taskId, int connectionId, int requestCode) {
            this.kind = kind;
            this.taskId = taskId;
            this.connectionId = connectionId;
            this.requestCode = requestCode;
        }

        boolean opensMainApp() {
            return kind == ClickTargetKind.MAIN_APP;
        }

        boolean opensCompactProgress() {
            return kind == ClickTargetKind.COMPACT_PROGRESS;
        }

        @Override
        public String toString() {
            return "ClickTarget{" + kind + ", taskId=" + taskId
                    + ", connectionId=" + connectionId + ", requestCode=" + requestCode + '}';
        }
    }

    /**
     * 通知点击要落到哪里。规则只由当前通知帧决定，可离线确定性验证：
     * <ul>
     *   <li><b>连接级传输</b>（帧带 connectionId &gt;= 0，taskId &lt;= 0）：手动发送、手动接收、
     *       ←复制拉取、电脑推送自动拉取 → {@link ClickTargetKind#COMPACT_PROGRESS}。
     *       绝不回主界面：用户点通知只想重新看到那张紧凑的进度卡片；</li>
     *   <li><b>分享任务</b>（taskId &gt; 0，含队列里准备/排队中的任务面板）：
     *       {@link ClickTargetKind#SHARE_TASK_PANEL} → ShareActivity（Dialog 小窗），
     *       复用既有按 taskId 绑定任务/队列/取消确认的能力；</li>
     *   <li><b>空闲</b>（没有进行中的传输、也没有未收尾任务）：{@link ClickTargetKind#MAIN_APP}，
     *       常驻通知点了才正常打开主界面。</li>
     * </ul>
     */
    static ClickTarget clickTargetFor(Frame frame) {
        if (frame == null) {
            return clickTargetFor(-1, -1);
        }
        return clickTargetFor(frame.targetTaskId, frame.connectionId);
    }

    static ClickTarget clickTargetFor(int targetTaskId, int connectionId) {
        // 连接级优先按 connectionId 判：任务级视图的 connectionId 恒为 -1，不会误入这里
        if (connectionId >= 0 && targetTaskId <= 0) {
            return new ClickTarget(ClickTargetKind.COMPACT_PROGRESS, -1, connectionId,
                    REQUEST_COMPACT_PROGRESS_BASE + connectionId);
        }
        if (targetTaskId > 0) {
            return new ClickTarget(ClickTargetKind.SHARE_TASK_PANEL, targetTaskId, -1,
                    REQUEST_TASK_PANEL_BASE + targetTaskId);
        }
        return new ClickTarget(ClickTargetKind.MAIN_APP, -1, -1, REQUEST_MAIN_APP);
    }

    /**
     * 服务自有通知心跳的调度状态（纯状态机）。
     *
     * <p>ServerService 只负责把“排下一拍”交给 mainHandler；该不该排、是否已经排过、
     * 停止/重建后旧的那一拍还能不能继续，全由这里决定，便于离线确定性验证：
     * <ul>
     *   <li>{@link #ensureScheduled()}：幂等——已在队列里/已封停时返回 false，不会重复起第二条链；</li>
     *   <li>{@link #onTickStart()}：消费一拍；封停后返回 false，run() 直接退出不再排下一拍；</li>
     *   <li>{@link #reschedule()}：封停后拒绝续命；正常时把 scheduled 置回 true；</li>
     *   <li>{@link #block()}：停止（stopping / onDestroy）——立刻失效在途的拍并清 scheduled；</li>
     *   <li>{@link #reopen()}：服务同一实例被重新拉起 / 重建：清封停、换代次，旧代次的 tick 不得再续命。</li>
     * </ul>
     */
    static final class Ticker {
        private boolean scheduled;
        /** 一拍正在执行（onTickStart 之后、reschedule/block 之前）：期间 ensure 不再排第二条链 */
        private boolean ticking;
        private boolean blocked;
        private long generation;

        boolean isScheduled() {
            return scheduled;
        }

        boolean isBlocked() {
            return blocked;
        }

        long generation() {
            return generation;
        }

        /** 确保只有一条链：封停或已经排着时不再排 */
        boolean ensureScheduled() {
            if (blocked || scheduled || ticking) {
                return false;
            }
            scheduled = true;
            return true;
        }

        /** 一拍跑完后排下一拍：封停后拒绝续命 */
        boolean reschedule() {
            if (blocked) {
                scheduled = false;
                ticking = false;
                return false;
            }
            scheduled = true;
            ticking = false;
            return true;
        }

        /** 一拍开始：封停后返回 false（旧回调不得再刷新，也不得再排下一拍） */
        boolean onTickStart() {
            scheduled = false;
            if (blocked) {
                ticking = false;
                return false;
            }
            ticking = true;
            return true;
        }

        /** 停止/销毁：封停并换代次，之后任何 ensure/reschedule/onTickStart 都拒绝 */
        void block() {
            blocked = true;
            scheduled = false;
            ticking = false;
            generation++;
        }

        /** 同一实例重新启用：清封停并换代次，旧代次的在途 tick 不能续命 */
        void reopen() {
            blocked = false;
            scheduled = false;
            ticking = false;
            generation++;
        }
    }

    /**
     * 分享任务子通知的内容签名（{@code buildTaskNotification} 渲染它，{@code syncTaskNotifications}
     * 拿它去重）。以前每帧把队列里每个任务都重新 notify 一遍：多任务时一帧就是 1+N 次入队，
     * 超过系统每个包每秒 5 次的入队速率就会被整帧丢弃（总通知一起遭殃）。
     *
     * @param pausedByConnection 电脑端暂停了共享连接（任务 state 仍是 SENDING，但实际已停）
     */
    static String taskChildSignature(int taskId, int state, long doneBytes, long totalBytes,
                                     long speed, int aheadCount, boolean pausedByConnection) {
        return taskId + "\u001f" + state + "\u001f" + doneBytes + "\u001f" + totalBytes
                + "\u001f" + speed + "\u001f" + aheadCount + "\u001f"
                + (pausedByConnection ? "paused-by-peer" : "free");
    }

}
