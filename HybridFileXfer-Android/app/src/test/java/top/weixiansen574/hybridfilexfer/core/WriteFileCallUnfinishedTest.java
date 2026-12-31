package top.weixiansen574.hybridfilexfer.core;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertTrue;

import org.junit.Test;

import java.nio.ByteBuffer;
import java.nio.channels.FileChannel;
import java.util.Arrays;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.LinkedBlockingDeque;

/**
 * 「取消（删除）」只清理未写完文件的权威判定测试。
 *
 * <p>判定只看写盘侧内存日志（{@link ResumeJournal#allDone()}），不看调用方会滞后的
 * live.name / live.done；覆盖审阅指出的三类危险场景：刚写完、换文件间隙、取消竞态。
 */
public class WriteFileCallUnfinishedTest {

    private static ResumeJournal done(long totalSize) {
        ResumeJournal j = ResumeJournal.create(totalSize, 123L, 1024L);
        for (long i = 0; i < j.blockCount(); i++) {
            j.mark(i);
        }
        assertTrue(j.allDone());
        return j;
    }

    private static ResumeJournal partial(long totalSize, int blocksDone) {
        ResumeJournal j = ResumeJournal.create(totalSize, 123L, 1024L);
        for (long i = 0; i < blocksDone; i++) {
            j.mark(i);
        }
        assertFalse(j.allDone());
        return j;
    }

    private static Map<String, ResumeJournal> journals(Object... kv) {
        Map<String, ResumeJournal> map = new LinkedHashMap<>();
        for (int i = 0; i < kv.length; i += 2) {
            map.put((String) kv[i], (ResumeJournal) kv[i + 1]);
        }
        return map;
    }

    @Test
    public void justFinishedFileIsExcludedEvenIfStillPresentInJournalTable() {
        // closeJournal 还没来得及从 journals 摘掉：allDone=true 是权威事实，不删
        Map<String, ResumeJournal> map = journals("/dl/file1.bin", done(4096));
        assertTrue(WriteFileCall.selectUnfinished(map).isEmpty());
    }

    @Test
    public void gapBetweenFilesDeletesNothingEvenIfCallerStillNamesPreviousFinishedFile() {
        // file1 已写完；file2 还没收到首块、写盘侧没有它的日志。调用方的 live.name 仍可能指 file1。
        Map<String, ResumeJournal> map = journals("/dl/file1.bin", done(4096));
        List<String> selected = WriteFileCall.selectUnfinished(map);
        assertTrue(selected.isEmpty());
        assertFalse(selected.contains("/dl/file1.bin"));
    }

    @Test
    public void inProgressFileIsSelectedForDeletion() {
        Map<String, ResumeJournal> map = journals("/dl/big.bin", partial(10 * 1024, 3));
        assertEquals(Collections.singletonList("/dl/big.bin"), WriteFileCall.selectUnfinished(map));
    }

    @Test
    public void mixedBatchOnlyIncompleteFilesAreSelectedAndCompletedAreUntouched() {
        Map<String, ResumeJournal> map = new LinkedHashMap<>();
        map.put("/dl/a-done.bin", done(2048));
        map.put("/dl/b-in-progress.bin", partial(4096, 1));
        // c 尚未打开：不在 journals；d 也已完成但日志未摘
        map.put("/dl/d-done.bin", done(1024));
        List<String> selected = WriteFileCall.selectUnfinished(map);
        assertEquals(Collections.singletonList("/dl/b-in-progress.bin"), selected);
        assertFalse(selected.contains("/dl/a-done.bin"));
        assertFalse(selected.contains("/dl/d-done.bin"));
    }

    @Test
    public void cancelRaceIfLastBlockLandsBeforeSelectionFileIsNoLongerSelected() {
        ResumeJournal inFlight = partial(4 * 1024, 3);
        Map<String, ResumeJournal> map = journals("/dl/racing.bin", inFlight);
        // 取消请求刚到时还没写完：入选
        assertEquals(Collections.singletonList("/dl/racing.bin"), WriteFileCall.selectUnfinished(map));
        // 写盘线程在收尾等待期间补上最后一块：权威状态变成完成 → 不再入选
        inFlight.mark(3);
        assertTrue(inFlight.allDone());
        assertTrue(WriteFileCall.selectUnfinished(map).isEmpty());
    }

    @Test
    public void cancelRaceIfBlocksStillMissingAfterWaitFileStaysSelected() {
        ResumeJournal stillPartial = partial(4 * 1024, 2);
        Map<String, ResumeJournal> map = journals("/dl/stuck.bin", stillPartial, "/dl/finished.bin", done(2048));
        // 收尾等待超时后仍在 journals 且未 allDone：只删它，已完成的仍不入选
        assertEquals(Collections.singletonList("/dl/stuck.bin"), WriteFileCall.selectUnfinished(map));
    }

    @Test
    public void emptyOrNullJournalTableSelectsNothing() {
        assertTrue(WriteFileCall.selectUnfinished(null).isEmpty());
        assertTrue(WriteFileCall.selectUnfinished(new LinkedHashMap<>()).isEmpty());
    }

    @Test
    public void freshWriteFileCallHasNoUnfinishedPaths() {
        WriteFileCall call = new WriteFileCall(new LinkedBlockingDeque<ByteBuffer>(), 1) {
            @Override protected void createParentDirIfNotExists(String p) { }
            @Override protected void tryMkdirs(String p) { }
            @Override protected FileChannel createAndOpenFile(String p, long l) { return null; }
            @Override protected void closeFile() { }
            @Override protected boolean setFileLastModified(String p, long t) { return true; }
            @Override public Void call() { return null; }
        };
        assertTrue(call.unfinishedPaths().isEmpty());
        assertEquals(Arrays.asList(), call.unfinishedPaths());
    }
}
