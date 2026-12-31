package top.weixiansen574.hybridfilexfer;

import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;
import android.os.Build;
import android.util.Log;

import androidx.core.app.NotificationCompat;

import top.weixiansen574.hybridfilexfer.compose.MiuixMainActivity;
import top.weixiansen574.hybridfilexfer.core.pairing.PairingRequests;
import top.weixiansen574.hybridfilexfer.core.pairing.UiPairingConfirmer;

/**
 * 电脑请求六位码配对时在通知栏/通知横幅显示请求，不要求多轨快传界面已经在前台。
 * 通知本身显示六位码；点击后打开主界面，由 PairingPromptHost 展示同一份待确认请求。
 */
public final class PairingNotifier implements UiPairingConfirmer.Notifier {
    private static final String TAG = "PairingNotifier";
    static final String CHANNEL_ID = "hfx_pairing_requests";
    static final int NOTIFICATION_ID = 5741;

    private final Context context;
    private final Object lock = new Object();
    private PairingRequests.Request shown;

    public PairingNotifier(Context context) {
        this.context = context.getApplicationContext();
    }

    @Override
    public void onPending(PairingRequests.Request request) {
        synchronized (lock) {
            shown = request;
        }
        try {
            NotificationManager manager = context.getSystemService(NotificationManager.class);
            if (manager == null) {
                return;
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                NotificationChannel channel = new NotificationChannel(CHANNEL_ID,
                        "配对请求", NotificationManager.IMPORTANCE_HIGH);
                channel.setDescription("电脑请求六位码配对时显示配对码");
                channel.setShowBadge(true);
                manager.createNotificationChannel(channel);
            }

            Intent openIntent = new Intent(context, MiuixMainActivity.class);
            openIntent.setFlags(Intent.FLAG_ACTIVITY_NEW_TASK
                    | Intent.FLAG_ACTIVITY_CLEAR_TOP | Intent.FLAG_ACTIVITY_SINGLE_TOP);
            PendingIntent contentIntent = PendingIntent.getActivity(context, NOTIFICATION_ID,
                    openIntent, PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);

            String code = formatSas(request.sasCode);
            String peer = request.peerName == null ? "" : request.peerName;
            String bigText = "电脑：" + peer + "\n六位码：" + code + "\n点击打开多轨快传核对并确认";
            NotificationCompat.Builder builder = new NotificationCompat.Builder(context, CHANNEL_ID)
                    .setSmallIcon(R.drawable.baseline_upload_24)
                    .setContentTitle("电脑请求配对")
                    .setContentText("六位码：" + code)
                    .setStyle(new NotificationCompat.BigTextStyle().bigText(bigText))
                    .setContentIntent(contentIntent)
                    .setCategory(NotificationCompat.CATEGORY_EVENT)
                    .setPriority(NotificationCompat.PRIORITY_HIGH)
                    .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
                    .setOngoing(true)
                    .setOnlyAlertOnce(false)
                    .setAutoCancel(false);
            manager.notify(NOTIFICATION_ID, builder.build());
        } catch (Throwable error) {
            // 通知不是配对协议的一部分：通知失败时仍保留请求，用户打开应用也能确认。
            Log.w(TAG, "无法显示配对请求通知", error);
        }
    }

    @Override
    public void onResolved(PairingRequests.Request request) {
        synchronized (lock) {
            if (shown != request) {
                return;
            }
            shown = null;
        }
        try {
            NotificationManager manager = context.getSystemService(NotificationManager.class);
            if (manager != null) {
                manager.cancel(NOTIFICATION_ID);
            }
        } catch (Throwable error) {
            Log.w(TAG, "无法清除配对请求通知", error);
        }
    }

    public static String formatSas(String raw) {
        if (raw == null) {
            return "";
        }
        String code = raw.trim();
        return code.length() > 3 ? code.substring(0, 3) + " " + code.substring(3) : code;
    }
}
