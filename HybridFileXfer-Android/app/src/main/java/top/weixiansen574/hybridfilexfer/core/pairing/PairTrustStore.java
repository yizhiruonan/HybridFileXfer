package top.weixiansen574.hybridfilexfer.core.pairing;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/**
 * 已配对设备表（{@code getFilesDir()/pairing/trusted.json}）。
 *
 * <p>文件形状与电脑侧 {@code trusted.json} 一致（{@code {"version":1,"devices":[...]}}），
 * 排查时两端看的是同一种东西。但**解析器是手写的**，不用 org.json：org.json 只存在于
 * android.jar 里，JVM 单测一碰就是 {@code Stub!}，那会让「配对是否被记住」这种最关键、
 * 也最容易悄悄退化的逻辑只能靠真机验证。手写解析器只认我们自己写出来的形状。
 *
 * <p>坏文件不静默丢：改名 {@code .corrupt} 留着现场，然后按空表继续 —— 否则用户会卡在
 * 「一开配对就崩」上，连重新配对的机会都没有。
 */
public final class PairTrustStore {
    public static final String FILE_NAME = "trusted.json";
    public static final int FORMAT_VERSION = 1;

    /** 一条已配对设备。 */
    public static final class Device {
        private final byte[] fingerprint;
        public String name;
        public long pairedAt;
        public long lastSeen;

        Device(byte[] fingerprint, String name, long pairedAt, long lastSeen) {
            this.fingerprint = fingerprint;
            this.name = name == null ? "" : name;
            this.pairedAt = pairedAt;
            this.lastSeen = lastSeen;
        }

        public byte[] fingerprint() {
            return fingerprint.clone();
        }

        public String fingerprintText() {
            return PairIdentity.text(fingerprint);
        }

        @Override
        public String toString() {
            return name + "(" + fingerprintText() + ")";
        }
    }

    private final File file;
    private final List<Device> devices = new ArrayList<>();

    private PairTrustStore(File file) {
        this.file = file;
    }

    /** 读信任表；文件不存在就是空表，坏文件改名 .corrupt 后按空表继续。 */
    public static PairTrustStore load(File dir) throws IOException {
        if (dir == null) {
            throw new IOException("配对目录为空");
        }
        if (!dir.isDirectory() && !dir.mkdirs() && !dir.isDirectory()) {
            throw new IOException("无法创建配对目录（不可写？）：" + dir);
        }
        File file = new File(dir, FILE_NAME);
        PairTrustStore store = new PairTrustStore(file);
        if (!file.isFile()) {
            return store;
        }
        String json = new String(Files.readAllBytes(file.toPath()), StandardCharsets.UTF_8);
        try {
            store.devices.addAll(parse(json));
        } catch (IOException e) {
            File aside = new File(dir, FILE_NAME + ".corrupt");
            if (aside.exists()) {
                aside.delete();
            }
            if (!file.renameTo(aside)) {
                throw new IOException("信任表损坏且无法移开：" + file, e);
            }
            store.devices.clear();
        }
        return store;
    }

    public int size() {
        return devices.size();
    }

    public List<Device> devices() {
        return Collections.unmodifiableList(devices);
    }

    public Device get(byte[] fingerprint) {
        for (Device d : devices) {
            if (java.util.Arrays.equals(d.fingerprint(), fingerprint)) {
                return d;
            }
        }
        return null;
    }

    public boolean isTrusted(byte[] fingerprint) {
        return get(fingerprint) != null;
    }

    /**
     * 记一台设备。true = 新增；false = 本来就有（只刷新 last_seen，不动 paired_at ——
     * 「第一次配对是什么时候」是用户看得见的信任依据，不能被一次重连覆盖）。
     */
    public boolean add(byte[] fingerprint, String name, long now) {
        Device existing = get(fingerprint);
        if (existing != null) {
            existing.lastSeen = Math.max(existing.lastSeen, now);
            if (name != null && !name.isEmpty()) {
                existing.name = name;
            }
            return false;
        }
        devices.add(new Device(fingerprint.clone(), name, now, now));
        return true;
    }

    /** 只刷新最后一次在线时间（普通认证通过时调用）。 */
    public void touch(byte[] fingerprint, long now) {
        Device d = get(fingerprint);
        if (d != null) {
            d.lastSeen = Math.max(d.lastSeen, now);
        }
    }

    /** 原子写：先写临时文件再改名，中途失败不会留下半截的信任表。 */
    public void save() throws IOException {
        File tmp = new File(file.getParentFile(), file.getName() + ".tmp");
        try (FileOutputStream out = new FileOutputStream(tmp)) {
            out.write(toJson().getBytes(StandardCharsets.UTF_8));
            out.getFD().sync();
        }
        if (!tmp.renameTo(file)) {
            tmp.delete();
            throw new IOException("信任表写入失败（目录不可写？）：" + file);
        }
    }

    String toJson() {
        StringBuilder sb = new StringBuilder(64 + devices.size() * 96);
        sb.append("{\"version\":").append(FORMAT_VERSION).append(",\"devices\":[");
        for (int i = 0; i < devices.size(); i++) {
            Device d = devices.get(i);
            if (i > 0) {
                sb.append(',');
            }
            sb.append("{\"fp\":\"").append(hex(d.fingerprint())).append("\"");
            sb.append(",\"name\":");
            if (d.name.isEmpty()) {
                sb.append("null");
            } else {
                sb.append('"').append(escape(d.name)).append('"');
            }
            sb.append(",\"paired_at\":").append(d.pairedAt);
            sb.append(",\"last_seen\":").append(d.lastSeen);
            sb.append('}');
        }
        sb.append("]}");
        return sb.toString();
    }

    private static List<Device> parse(String json) throws IOException {
        List<Device> list = new ArrayList<>();
        int at = json.indexOf("\"devices\"");
        if (at < 0) {
            throw new IOException("信任表里没有 devices 字段");
        }
        int open = json.indexOf('[', at);
        int close = open < 0 ? -1 : json.lastIndexOf(']');
        if (open < 0 || close < open) {
            throw new IOException("devices 不是数组");
        }
        String body = json.substring(open + 1, close);
        int pos = 0;
        while (true) {
            int objOpen = body.indexOf('{', pos);
            if (objOpen < 0) {
                break;
            }
            int objClose = body.indexOf('}', objOpen);
            if (objClose < 0) {
                throw new IOException("设备对象没有闭合");
            }
            String obj = body.substring(objOpen + 1, objClose);
            String fpHex = stringField(obj, "fp");
            if (fpHex == null || fpHex.length() != PairIdentity.FINGERPRINT_LEN * 2) {
                throw new IOException("设备指纹不合法：" + fpHex);
            }
            list.add(new Device(unhex(fpHex), unescape(stringField(obj, "name")),
                    longField(obj, "paired_at"), longField(obj, "last_seen")));
            pos = objClose + 1;
        }
        return list;
    }

    private static String stringField(String obj, String key) throws IOException {
        int at = obj.indexOf('"' + key + '"');
        if (at < 0) {
            return null;
        }
        int colon = obj.indexOf(':', at);
        if (colon < 0) {
            throw new IOException("字段 " + key + " 缺少值");
        }
        int i = colon + 1;
        while (i < obj.length() && Character.isWhitespace(obj.charAt(i))) {
            i++;
        }
        if (i < obj.length() && obj.charAt(i) == 'n') {
            return null; // null
        }
        if (i >= obj.length() || obj.charAt(i) != '"') {
            throw new IOException("字段 " + key + " 不是字符串");
        }
        StringBuilder sb = new StringBuilder();
        i++;
        while (i < obj.length()) {
            char c = obj.charAt(i);
            if (c == '\\' && i + 1 < obj.length()) {
                sb.append(obj.charAt(i + 1));
                i += 2;
                continue;
            }
            if (c == '"') {
                return sb.toString();
            }
            sb.append(c);
            i++;
        }
        throw new IOException("字段 " + key + " 的字符串没有结束");
    }

    private static long longField(String obj, String key) {
        int at = obj.indexOf('"' + key + '"');
        if (at < 0) {
            return 0;
        }
        int colon = obj.indexOf(':', at);
        int i = colon + 1;
        while (i < obj.length() && !Character.isDigit(obj.charAt(i)) && obj.charAt(i) != '-') {
            i++;
        }
        int start = i;
        while (i < obj.length() && (Character.isDigit(obj.charAt(i)) || obj.charAt(i) == '-')) {
            i++;
        }
        if (start >= i) {
            return 0;
        }
        try {
            return Long.parseLong(obj.substring(start, i));
        } catch (NumberFormatException e) {
            return 0;
        }
    }

    private static String escape(String s) {
        StringBuilder sb = new StringBuilder(s.length() + 8);
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c == '"') {
                sb.append("\\\"");
            } else if (c == '\\') {
                sb.append("\\\\");
            } else if (c == '\n') {
                sb.append("\\n");
            } else if (c == '\r') {
                sb.append("\\r");
            } else {
                sb.append(c);
            }
        }
        return sb.toString();
    }

    private static String unescape(String s) {
        if (s == null) {
            return "";
        }
        return s.replace("\\n", "\n").replace("\\r", "\r");
    }

    private static String hex(byte[] b) {
        StringBuilder sb = new StringBuilder(b.length * 2);
        for (byte x : b) {
            sb.append(String.format("%02x", x & 0xff));
        }
        return sb.toString();
    }

    private static byte[] unhex(String s) throws IOException {
        if ((s.length() & 1) != 0) {
            throw new IOException("十六进制长度是奇数");
        }
        byte[] out = new byte[s.length() / 2];
        for (int i = 0; i < out.length; i++) {
            try {
                out[i] = (byte) Integer.parseInt(s.substring(i * 2, i * 2 + 2), 16);
            } catch (NumberFormatException e) {
                throw new IOException("十六进制不合法：" + s + "），请删掉后重新配对");
            }
        }
        return out;
    }
}
