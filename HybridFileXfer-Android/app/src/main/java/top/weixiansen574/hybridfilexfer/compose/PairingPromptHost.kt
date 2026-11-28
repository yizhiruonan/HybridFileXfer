package top.weixiansen574.hybridfilexfer.compose

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import kotlinx.coroutines.delay
import top.weixiansen574.hybridfilexfer.core.pairing.PairingHub
import top.weixiansen574.hybridfilexfer.core.pairing.PairingRequests

/**
 * 「六位码确认」对话框：配对流程里唯一需要用户动手的地方。
 *
 * <p>为什么挂在**根布局**而不是设置页：确认框要在用户做任何事的时候都能看到。
 * 挂设置页的话，用户在文件列表页等电脑连进来时根本看不到这个框，只会觉得"连不上"。
 *
 * <p>三条交互约定（都是"别让用户莫名其妙连不上"）：
 * <ul>
 *   <li>**点外部不做任何事**：这是安全确认框，误触一下就把连接拒掉，用户只会看到"连不上"；</li>
 *   <li>**返回键 = 取消**：用户明确按了返回，那是意图，照办；</li>
 *   <li>**倒计时到点自动消失**：超时由 [PairingHub.pending] 收尾，界面上不会留一个点不动的框。</li>
 * </ul>
 */
@Composable
fun PairingPromptHost() {
    var request by remember { mutableStateOf<PairingRequests.Request?>(null) }
    var remainingSeconds by remember { mutableIntStateOf(0) }

    LaunchedEffect(Unit) {
        while (true) {
            val pending = PairingHub.pending()
            request = pending
            remainingSeconds = if (pending == null) {
                0
            } else {
                ((pending.deadlineMs - System.currentTimeMillis()) / 1000L).toInt().coerceAtLeast(0)
            }
            delay(250)
        }
    }

    val current = request ?: return

    Dialog(
        // 只有返回键会走到这里（外部点击已在下面关掉）
        onDismissRequest = { PairingHub.cancel(current) },
        properties = DialogProperties(dismissOnBackPress = true, dismissOnClickOutside = false),
    ) {
        Surface(shape = RoundedCornerShape(20.dp), tonalElevation = 6.dp) {
            Column(
                modifier = Modifier.padding(horizontal = 24.dp, vertical = 20.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Text("配对请求", fontSize = 18.sp, fontWeight = FontWeight.SemiBold)
                Text("电脑：${current.peerName}", fontSize = 14.sp)
                Text(
                    "六位码：${current.sasCode.chunked(3).joinToString(" ")}",
                    fontSize = 22.sp,
                    fontWeight = FontWeight.Bold,
                    fontFamily = FontFamily.Monospace,
                )
                Text(
                    "请核对电脑屏幕上显示的码与这里一致，再点确认。${remainingSeconds} 秒后失效。",
                    fontSize = 13.sp,
                )
                androidx.compose.foundation.layout.Row(
                    modifier = Modifier.padding(top = 6.dp),
                    horizontalArrangement = Arrangement.spacedBy(8.dp, androidx.compose.ui.Alignment.End),
                ) {
                    TextButton(onClick = { PairingHub.cancel(current) }) { Text("取消") }
                    TextButton(onClick = { PairingHub.approve(current) }) { Text("确认") }
                }
            }
        }
    }
}
