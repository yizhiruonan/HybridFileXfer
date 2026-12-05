package top.weixiansen574.hybridfilexfer.core.pairing;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.file.Files;
import java.security.GeneralSecurityException;
import java.security.KeyFactory;
import java.security.KeyPair;
import java.security.MessageDigest;
import java.security.PrivateKey;
import java.security.PublicKey;
import java.security.Signature;
import java.security.spec.PKCS8EncodedKeySpec;

/**
 * 手机的长期身份密钥：首次配对时生成，之后一直用同一把（信任表记的是它的指纹）。
 *
 * <p><b>为什么落在 {@code getFilesDir()/pairing/}</b>（而不是外部存储）：外部存储上的文件别的
 * 应用能读、用户能拷走、卸载也不清理。一把能被拷走的私钥等于没有身份 —— 指纹就不再是「这台
 * 手机」，而是「任何拿到这个文件的人」。{@code getFilesDir()} 是应用私有目录，不要权限，卸载即清。
 * 代价是重装即失效（所有配对记录作废），这是有意的取舍。
 *
 * <p><b>为什么要两个文件</b>：PKCS#8 里只有私钥标量 d，没有公钥点 Q；由 d 反推 Q 得自己做
 * 椭圆曲线乘法，是最容易写错、也最难测的一段。所以把已经算出来的 65 字节公钥单独存成
 * {@code identity.pub}，读回时用「签名 + 自验证」确认两个文件是一对 —— 一次极性检查就能
 * 挡住「两个文件被换掉一半」这种最难查的情况。（电脑侧用 ring，PKCS#8 里带公钥，所以那边
 * 一个文件就够；差的只是存储方式，线上格式完全一致。）
 *
 * <p><b>写失败必须报错，不许「临时生成凑合用」</b>：那样用户配完对、重启后又变回陌生设备，
 * 症状是「配完又连不上」，日志里还看不出原因。
 */
public final class PairIdentity {
    public static final String FILE_NAME = "identity.pk8";
    public static final String PUB_FILE_NAME = "identity.pub";
    /** 指纹长度（SHA-256）。 */
    public static final int FINGERPRINT_LEN = 32;
    /** 界面上显示的指纹前缀字节数。 */
    public static final int FINGERPRINT_SHOW = 16;

    private final PrivateKey privateKey;
    private final PublicKey publicKey;
    private final byte[] publicRaw;
    private final byte[] fingerprint;

    private PairIdentity(PrivateKey privateKey, PublicKey publicKey, byte[] publicRaw)
            throws GeneralSecurityException {
        this.privateKey = privateKey;
        this.publicKey = publicKey;
        this.publicRaw = publicRaw;
        this.fingerprint = MessageDigest.getInstance("SHA-256").digest(publicRaw);
    }

    /**
     * 从目录里读身份；没有就生成并落盘。
     *
     * <p>「文件存在但读不出来」不当成「没有身份」：那会把一次磁盘故障变成一次静默的换身份，
     * 用户看到的是「所有配对突然失效」。所以先验证，验不过就抛错并保留现场。
     */
    public static PairIdentity loadOrCreate(File dir)
            throws IOException, GeneralSecurityException, PairException {
        if (dir == null) {
            throw new IOException("配对目录为空");
        }
        if (!dir.isDirectory() && !dir.mkdirs() && !dir.isDirectory()) {
            throw new IOException("无法创建配对目录（不可写？）：" + dir);
        }
        File privFile = new File(dir, FILE_NAME);
        File pubFile = new File(dir, PUB_FILE_NAME);
        if (privFile.isFile() && pubFile.isFile()) {
            byte[] pkcs8 = Files.readAllBytes(privFile.toPath());
            byte[] pubRaw = Files.readAllBytes(pubFile.toPath());
            if (pkcs8.length == 0 || pubRaw.length != PairWire.PUBKEY_LEN) {
                throw new IOException("身份文件长度不对（私钥 " + pkcs8.length + " 字节，公钥 "
                        + pubRaw.length + " 字节）：" + dir);
            }
            PrivateKey priv = KeyFactory.getInstance("EC")
                    .generatePrivate(new PKCS8EncodedKeySpec(pkcs8));
            PublicKey pub = PairCrypto.parsePublic(pubRaw);
            PairIdentity id = new PairIdentity(priv, pub, pubRaw.clone());
            id.selfCheck(dir);
            return id;
        }
        if (privFile.isFile() != pubFile.isFile()) {
            // 只剩一半：写入被打断，或有人手改过。这时候**不能**假装还有身份 ——
            // 拿私钥去连，电脑会按指纹认人失败；所以清掉重建，让「需要重新配对」成为明确事实。
            privFile.delete();
            pubFile.delete();
        }
        KeyPair pair = PairCrypto.generateIdentity();
        byte[] pkcs8 = pair.getPrivate().getEncoded();
        if (pkcs8 == null) {
            throw new IOException("私钥无法导出为 PKCS#8");
        }
        byte[] pubRaw = PairCrypto.rawPublic(pair.getPublic());
        // 先写公钥再写私钥：中途断电时停在「只有公钥」那一半，下次启动会清掉重建；
        // 反过来会留下「只有私钥」，那才是既没法用、又容易被误当成有效身份的状态。
        writeAtomically(pubFile, pubRaw);
        writeAtomically(privFile, pkcs8);
        return new PairIdentity(pair.getPrivate(), pair.getPublic(), pubRaw);
    }

    /** 用固定探针做一次签名并自验证，确认私钥与公钥文件确实是一对。 */
    private void selfCheck(File dir) throws GeneralSecurityException, IOException {
        byte[] probe = "hfx-pair-identity-probe".getBytes(java.nio.charset.StandardCharsets.US_ASCII);
        byte[] sig = sign(probe);
        if (!verify(publicRaw, probe, sig)) {
            throw new IOException("身份文件与公钥文件不一致（可能被替换过），请删掉后重新配对：" + dir);
        }
    }

    private static void writeAtomically(File file, byte[] bytes) throws IOException {
        File tmp = new File(file.getParentFile(), file.getName() + ".tmp");
        try (FileOutputStream out = new FileOutputStream(tmp)) {
            out.write(bytes);
            out.getFD().sync();
        }
        if (!tmp.renameTo(file)) {
            // 先写临时文件再改名：直接覆盖的话，写到一半断电就留下一个半截的私钥文件。
            tmp.delete();
            throw new IOException("身份文件写入失败（目录不可写？）：" + file);
        }
    }

    public PublicKey publicKey() {
        return publicKey;
    }

    public PrivateKey privateKey() {
        return privateKey;
    }

    public byte[] publicRaw() {
        return publicRaw.clone();
    }

    public byte[] fingerprint() {
        return fingerprint.clone();
    }

    /** 界面上显示的指纹：前 16 字节的小写十六进制（与电脑侧 fingerprint_text 一致）。 */
    public String fingerprintText() {
        return text(fingerprint);
    }

    static String text(byte[] fp) {
        StringBuilder sb = new StringBuilder(FINGERPRINT_SHOW * 2);
        for (int i = 0; i < FINGERPRINT_SHOW && i < fp.length; i++) {
            sb.append(String.format("%02x", fp[i] & 0xff));
        }
        return sb.toString();
    }

    /** ECDSA-P256-SHA256 签名，DER 编码（70~72 字节），与电脑侧 identity::sign 一致。 */
    public byte[] sign(byte[] data) throws GeneralSecurityException {
        Signature signer = Signature.getInstance("SHA256withECDSA");
        signer.initSign(privateKey);
        signer.update(data);
        return signer.sign();
    }

    /** 验证对端签名（对端公钥是 65 字节未压缩点，签名是 DER）。 */
    public static boolean verify(byte[] peerRawPub, byte[] data, byte[] derSig) {
        try {
            Signature verifier = Signature.getInstance("SHA256withECDSA");
            verifier.initVerify(PairCrypto.parsePublic(peerRawPub));
            verifier.update(data);
            return verifier.verify(derSig);
        } catch (Exception e) {
            // 验签失败（含格式错误）一律 false：调用方只需要「过 / 不过」一个结论。
            return false;
        }
    }

    /** 计算任意公钥的指纹（信任表比对用）。 */
    public static byte[] fingerprintOf(byte[] rawPublic) throws GeneralSecurityException {
        return MessageDigest.getInstance("SHA-256").digest(rawPublic);
    }
}
