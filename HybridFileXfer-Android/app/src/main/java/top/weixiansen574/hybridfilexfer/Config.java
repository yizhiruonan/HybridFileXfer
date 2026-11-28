package top.weixiansen574.hybridfilexfer;

import android.content.Context;
import android.content.SharedPreferences;

public class Config {
    public static final int MODE_NORMAL = 0;
    public static final int MODE_ROOT = 1;
    private static Config instance;
    SharedPreferences preferences;

    public Config(SharedPreferences preferences) {
        this.preferences = preferences;
    }

    public static synchronized Config getInstance(Context context) {
        if (instance == null){
            instance = new Config(context.getApplicationContext().getSharedPreferences("config",Context.MODE_PRIVATE));
        }
        return instance;
    }

    public int getMode(){
        return preferences.getInt("mode",MODE_NORMAL);
    }

    public void setMode(int mode){
        preferences.edit().putInt("mode",mode).apply();
    }

    public int getServerPort() {
        return 5740;
    }

    /** 同时连接的电脑数量上限；每台电脑占用一份缓冲区块内存（默认 8 MiB） */
    public int getMaxConnections() {
        return Math.max(1, Math.min(5, preferences.getInt("max_connections", 3)));
    }

    public void setMaxConnections(int count) {
        preferences.edit().putInt("max_connections", Math.max(1, Math.min(5, count))).apply();
    }

    public int getLocalBufferCount() {
        return preferences.getInt("local_buffer_count",256);
    }

    public void setLocalBufferCount(int count){
        preferences.edit().putInt("local_buffer_count",count).apply();
    }

    public int getRemoteBufferCount() {
        return preferences.getInt("remote_buffer_count",512);
    }

    public void setRemoteBufferCount(int count){
        preferences.edit().putInt("remote_buffer_count",count).apply();
    }

    public void setClientIOMode(int mode){
        preferences.edit().putInt("client_io_mode",mode).apply();
    }

    public int getClientIOMode(){
        return preferences.getInt("client_io_mode", MODE_NORMAL);
    }

    public void setConnectServerControllerIp(String ip){
        preferences.edit().putString("connect_server_controller_ip",ip).apply();
    }

    public String getConnectServerControllerIp(){
        return preferences.getString("connect_server_controller_ip","");
    }

    /** 是否允许在后台自动等待电脑连接（插上数据线即连接） */
    public boolean isAutoConnectEnabled() {
        return preferences.getBoolean("auto_connect", true);
    }

    public void setAutoConnectEnabled(boolean enabled) {
        preferences.edit().putBoolean("auto_connect", enabled).apply();
    }

    /**
     * 配对与加密（实验）：**默认关**。
     *
     * <p>默认关不是"不做"，而是因为确认框只存在于界面（见 PairingPromptHost）：打开之后
     * 每台新电脑都要在手机亮屏时点一次六位码。默认开等于把用户推进一个他还不理解的流程。
     *
     * <p>关着时行为必须与 3.7.1 逐字节一致（明文、无 PAIR 帧、无 HFXT 报头）——
     * 这条由 PairRecordGateTest 里对端 309 的那组用例守着。
     */
    public boolean isPairingEnabled() {
        return preferences.getBoolean("pairing_enabled", false);
    }

    public void setPairingEnabled(boolean enabled) {
        preferences.edit().putBoolean("pairing_enabled", enabled).apply();
    }

    /** 已启用的网卡名称，逗号分隔，例如 "USB_ADB,wlan0" */
    public String getEnabledInterfaceNames() {
        return preferences.getString("enabled_interfaces", "");
    }

    /** 界面缩放比例（0.8 - 1.1） */
    public float getUiScale() {
        return preferences.getFloat("ui_scale", 1.0f);
    }

    /** 手机端浏览电脑后选定的绝对接收目录，空表示用电脑端默认目录 */
    /** 被单独关闭的传输通道名（如 wlan0#3），逗号分隔 */
    public java.util.Set<String> getDisabledChannels() {
        java.util.Set<String> set = new java.util.LinkedHashSet<>();
        String raw = preferences.getString("disabled_channels", "");
        for (String part : raw.split(",")) {
            if (!part.trim().isEmpty()) {
                set.add(part.trim());
            }
        }
        return set;
    }

    public void setDisabledChannels(java.util.Set<String> channels) {
        preferences.edit().putString("disabled_channels", String.join(",", channels)).apply();
    }

    /** 上次各通道的速率，格式 "wlan0=70.2,wlan0#2=68.9"（MB/s） */
    public String getChannelSpeeds() {
        return preferences.getString("channel_speeds", "");
    }

    public void setChannelSpeeds(String speeds) {
        preferences.edit().putString("channel_speeds", speeds).apply();
    }

    /** 上次传输的峰值速率（字节/秒），0 表示没有记录 */
    public long getLastPeakBytesPerSecond() {
        return preferences.getLong("last_peak_bps", 0L);
    }

    public void setLastPeakBytesPerSecond(long bytesPerSecond) {
        preferences.edit().putLong("last_peak_bps", bytesPerSecond).apply();
    }

    /**
     * 主题的明暗三档：0 跟随系统 / 1 浅色 / 2 深色。下标直接对应下拉里的三项，也对应
     * Miuix [ColorSchemeMode] 的头三项（System / Light / Dark）。
     *
     * <p>3/4/5 是 3.1.0 里 Miuix 的 Monet 三档。现在"风格"单独成了一个维度（MIUIX / Material 3），
     * Monet 挪去当 Material 3 风格下的一个开关，明暗维度只留三档。**老配置读到 3/4/5 一律落到
     * 「深色」**：既不会读出越界下标，也不会把老用户丢回"跟随系统"变个样子 —— 不炸配置比语义整齐重要。
     */
    public int getThemeMode() {
        int mode = preferences.getInt("theme_mode", 0);
        if (mode >= 3) {
            return 2;
        }
        return mode < 0 ? 0 : mode;
    }

    public void setThemeMode(int mode) {
        preferences.edit().putInt("theme_mode", Math.max(0, Math.min(2, mode))).apply();
    }

    /**
     * 界面风格（和上面的明暗是**两个独立维度**）：0 = MIUIX（默认，升级后视觉与 3.7 完全一致）/ 1 = Material 3。
     *
     * <p>单独存一个键，是因为"换风格"和"换明暗"要能各自记住：用户可能想要 Material 3 + 深色，
     * 下次冷启动还得是 Material 3 + 深色。读的时候不认识的值一律当 0（MIUIX），
     * 老配置里没有这个键 → getInt 默认 0 → 老用户升级后还是原来的 MIUIX。
     */
    public int getUiStyle() {
        return preferences.getInt("ui_style", 0) == 1 ? 1 : 0;
    }

    public void setUiStyle(int style) {
        preferences.edit().putInt("ui_style", style == 1 ? 1 : 0).apply();
    }

    /**
     * 动态取色（Material You）：默认**关**。
     *
     * <p>默认关的理由：这个界面是"信息型"的（大量文字、状态、进度），品牌色统一比个性化重要；
     * 而且默认开会让截图/演示不可复现（颜色取决于设备壁纸）。用户想要个性化自己开。
     *
     * <p>只在 {@link #getUiStyle()} == 1（Material 3）时有意义，MIUIX 分支不看这个值。
     * Android 12（API 31）以下没有系统取色接口，读到了也只会走固定色板。
     */
    public boolean getDynamicColor() {
        return preferences.getBoolean("dynamic_color", false);
    }

    public void setDynamicColor(boolean enabled) {
        preferences.edit().putBoolean("dynamic_color", enabled).apply();
    }

    /** 限速（MB/s），0 表示不限速 */
    public int getSpeedLimitMbps() {
        return preferences.getInt("speed_limit_mbps", 0);
    }

    public void setSpeedLimitMbps(int mbps) {
        preferences.edit().putInt("speed_limit_mbps", Math.max(0, Math.min(1000, mbps))).apply();
    }

    /**
     * 每张网卡开几条传输通道（1~4，越大越能压满带宽）。
     *
     * <p><b>0 = 没设过</b>：由 {@code ServerService#channelsPerInterface} 按自动规则决定
     * （Wi-Fi / 以太网 4 条，USB、蓝牙 2 条），保持老版本的行为不变。
     *
     * <p>顺带记一笔：这个存取函数以前<b>没有任何调用者</b> —— 通道数是写死在
     * {@code ServerService.startServer} 里的，所以这里改了设置完全不生效。
     */
    public int getChannelsPerInterface() {
        int count = preferences.getInt("channels_per_interface", 0);
        return count >= 1 && count <= 4 ? count : 0;
    }

    public void setChannelsPerInterface(int count) {
        preferences.edit().putInt("channels_per_interface", Math.max(1, Math.min(4, count))).apply();
    }

    public String getRemoteAbsDir() {
        return preferences.getString("remote_abs_dir", "");
    }

    public void setRemoteAbsDir(String dir) {
        preferences.edit().putString("remote_abs_dir", dir).apply();
    }

    public String getRemoteSubDir() {
        return preferences.getString("remote_sub_dir", "");
    }

    /** 电脑推送到手机时的保存目录（绝对路径，空表示默认 Downloads/HybridFileXfer） */
    public String getPushDir() {
        return preferences.getString("push_dir", "");
    }

    public void setPushDir(String dir) {
        preferences.edit().putString("push_dir", dir == null ? "" : dir).apply();
    }

    /** 更新来源仓库，格式 user/repo，默认原项目 */
    public String getUpdateRepo() {
        // 更新固定在项目自己的仓库，不再暴露给用户在设置里改
        return preferences.getString("update_repo", "yizhiruonan/HybridFileXfer");
    }

    public void setUpdateRepo(String repo) {
        preferences.edit().putString("update_repo", repo).apply();
    }

    public void setRemoteSubDir(String dir) {
        preferences.edit().putString("remote_sub_dir", dir).apply();
    }

    public void setUiScale(float scale) {
        preferences.edit().putFloat("ui_scale", scale).apply();
    }

    public void setEnabledInterfaceNames(String names) {
        preferences.edit().putString("enabled_interfaces", names).apply();
    }

    /**
     * 被用户显式关掉的网卡名（逗号分隔）。
     *
     * <p>和 {@link #getEnabledInterfaceNames()} 的区别是「没记录的网卡默认开着」：
     * 蓝牙共享网络（bt-pan）、后插的网卡这类通道是后来才出现的，用户以前保存的启用列表里没有它，
     * 按老逻辑就永远冒不出来。只有用户自己在设置里取消勾选，才会写进这里。
     */
    public String getDisabledInterfaceNames() {
        return preferences.getString("disabled_interfaces", "");
    }

    public void setDisabledInterfaceNames(String names) {
        preferences.edit().putString("disabled_interfaces", names).apply();
    }

    /**
     * 用户**显式勾上过**的蓝牙共享网络网卡（逗号分隔，一般是 bt-pan）。
     *
     * <p>蓝牙通道默认不勾：它只有 0.2~0.3 MB/s，多轨切分时是最慢那条，会拖住收尾。
     * 但用户想用就得能开，所以单独记一份「勾过的蓝牙网卡」，和 enabled_interfaces 分开——
     * 后者是老的默认全开语义写进去的，里面可能早就有 bt-pan，分不清是不是用户自己想勾。
     */
    public String getEnabledBluetoothNames() {
        return preferences.getString("enabled_bluetooth", "");
    }

    public void setEnabledBluetoothNames(String names) {
        preferences.edit().putString("enabled_bluetooth", names).apply();
    }

    /** 各网卡指定的电脑IP，格式 "wlan0=192.168.1.100;wlan1=" */
    public String getInterfaceBindAddresses() {
        return preferences.getString("interface_bind_addresses", "");
    }

    public void setInterfaceBindAddresses(String value) {
        preferences.edit().putString("interface_bind_addresses", value).apply();
    }

    /** 「把通道开满」引导已经点过「不再提示」 */
    public boolean isBoostPromptDismissed() {
        return preferences.getBoolean("boost_prompt_dismissed", false);
    }

    public void setBoostPromptDismissed(boolean dismissed) {
        preferences.edit().putBoolean("boost_prompt_dismissed", dismissed).apply();
    }
}