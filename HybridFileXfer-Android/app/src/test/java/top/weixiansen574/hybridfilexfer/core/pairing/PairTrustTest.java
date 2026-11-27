package top.weixiansen574.hybridfilexfer.core.pairing;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import org.junit.Test;

import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.Arrays;

/**
 * B2 的验收用例：身份要「记住」，信任表要「写得进、读得出、坏了不炸」。
 *
 * <p>全部跑在 JVM 上，目录用临时目录注入（真机上就是 {@code getFilesDir()/pairing}）。
 * 这一层最容易被误判成「已经好了」：它只在**重启后**才见真章，所以每条用例都落盘再读回来。
 */
public class PairTrustTest {

    private static File tempDir() throws IOException {
        File dir = Files.createTempDirectory("pair-test").toFile();
        dir.deleteOnExit();
        return dir;
    }

    /** 身份必须跨进程保持：重读指纹不变，否则每次启动都变成陌生设备。 */
    @Test
    public void identitySurvivesReload() throws Exception {
        File dir = tempDir();
        PairIdentity first = PairIdentity.loadOrCreate(dir);
        PairIdentity again = PairIdentity.loadOrCreate(dir);

        assertArrayEquals(first.fingerprint(), again.fingerprint());
        assertArrayEquals(first.publicRaw(), again.publicRaw());
        assertEquals(32, first.fingerprint().length);
        assertEquals(32, first.fingerprintText().length());
        assertTrue(new File(dir, PairIdentity.FILE_NAME).isFile());
        assertTrue(new File(dir, PairIdentity.PUB_FILE_NAME).isFile());
        // 私钥读回来必须还能签名，并且电脑侧能用公钥验过（验签用的是 65 字节未压缩点）
        byte[] data = "hello".getBytes(StandardCharsets.US_ASCII);
        assertTrue(PairIdentity.verify(again.publicRaw(), data, again.sign(data)));
    }

    /** 两个不同的目录 = 两个不同的身份（避免「共用一份密钥」的隐蔽错误）。 */
    @Test
    public void differentDirsGiveDifferentIdentities() throws Exception {
        PairIdentity a = PairIdentity.loadOrCreate(tempDir());
        PairIdentity b = PairIdentity.loadOrCreate(tempDir());
        assertFalse(Arrays.equals(a.fingerprint(), b.fingerprint()));
    }

    /** 公钥文件被换掉时必须报错，不许「凑合着用」——那会让所有配对静默失效。 */
    @Test
    public void mismatchedKeyFilesAreRejected() throws Exception {
        File dir = tempDir();
        PairIdentity.loadOrCreate(dir);
        // 换一把别人的公钥：私钥签出来的东西它验不过
        PairIdentity other = PairIdentity.loadOrCreate(tempDir());
        Files.write(new File(dir, PairIdentity.PUB_FILE_NAME).toPath(), other.publicRaw());
        try {
            PairIdentity.loadOrCreate(dir);
            fail("公钥被换掉后仍然认为身份有效");
        } catch (IOException e) {
            assertTrue(e.getMessage().contains("不一致"));
        }
    }

    /** 只剩一个文件（写入被打断）：清掉重建，而不是假装还有身份。 */
    @Test
    public void halfWrittenIdentityIsRebuilt() throws Exception {
        File dir = tempDir();
        PairIdentity first = PairIdentity.loadOrCreate(dir);
        assertTrue(new File(dir, PairIdentity.FILE_NAME).delete());
        PairIdentity rebuilt = PairIdentity.loadOrCreate(dir);
        assertFalse(Arrays.equals(first.fingerprint(), rebuilt.fingerprint()));
    }

    /** 信任表：写盘再读回，字段一个不差（含 name 的引号/反斜杠转义）。 */
    @Test
    public void trustStoreRoundTrip() throws Exception {
        File dir = tempDir();
        byte[] fp1 = new byte[32];
        byte[] fp2 = new byte[32];
        Arrays.fill(fp1, (byte) 0x11);
        Arrays.fill(fp2, (byte) 0x22);
        String tricky = "PC \"A\" \\ 测试";

        PairTrustStore store = PairTrustStore.load(dir);
        assertTrue(store.add(fp1, tricky, 1000L));
        assertTrue(store.add(fp2, "PC-B", 2000L));
        store.save();

        PairTrustStore reloaded = PairTrustStore.load(dir);
        assertEquals(2, reloaded.size());
        assertTrue(reloaded.isTrusted(fp1));
        assertEquals(tricky, reloaded.get(fp1).name);
        assertEquals(1000L, reloaded.get(fp1).pairedAt);
        assertEquals(2000L, reloaded.get(fp2).pairedAt);
        assertNull(reloaded.get(new byte[32]));
    }

    /** 重复添加不覆盖 paired_at，只推进 last_seen（「什么时候配的」是给用户看的）。 */
    @Test
    public void repeatedAddKeepsPairingTime() throws Exception {
        File dir = tempDir();
        byte[] fp = new byte[32];
        Arrays.fill(fp, (byte) 7);
        PairTrustStore store = PairTrustStore.load(dir);
        assertTrue(store.add(fp, "A", 100L));
        assertFalse(store.add(fp, "A", 900L));
        assertEquals(100L, store.get(fp).pairedAt);
        assertEquals(900L, store.get(fp).lastSeen);
        store.touch(fp, 500L);
        assertEquals(900L, store.get(fp).lastSeen);
        store.touch(fp, 1200L);
        assertEquals(1200L, store.get(fp).lastSeen);
    }

    /** 坏文件改名 .corrupt 后按空表继续：用户还能重新配对，且现场没丢。 */
    @Test
    public void corruptStoreIsSetAside() throws Exception {
        File dir = tempDir();
        File file = new File(dir, PairTrustStore.FILE_NAME);
        Files.write(file.toPath(), "这不是 json".getBytes(StandardCharsets.UTF_8));

        PairTrustStore store = PairTrustStore.load(dir);
        assertEquals(0, store.size());
        assertFalse(file.exists());
        assertTrue(new File(dir, PairTrustStore.FILE_NAME + ".corrupt").isFile());
    }

    /** 写盘要落地：save 之后文件立刻可读（不是只有内存里对）。 */
    @Test
    public void savedFileIsReadableJson() throws Exception {
        File dir = tempDir();
        byte[] fp = new byte[32];
        Arrays.fill(fp, (byte) 3);
        PairTrustStore store = PairTrustStore.load(dir);
        store.add(fp, "PC", 42L);
        store.save();
        String json = new String(Files.readAllBytes(
                new File(dir, PairTrustStore.FILE_NAME).toPath()), StandardCharsets.UTF_8);
        assertTrue(json.startsWith("{\"version\":1"));
        assertNotNull(json);
        assertTrue(json.contains("\"paired_at\":42"));
        assertEquals(1, PairTrustStore.load(dir).size());
    }
}
