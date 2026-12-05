package dev.campfire.app;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;

/**
 * Keeps a call going while Campfire is in the background: Android stops
 * apps it can't see from using the microphone unless they show they're in
 * a call. The call itself runs in Rust; this only holds the notification.
 */
public class CallService extends Service {
    private static final String CHANNEL = "calls";
    private static final int NOTIFICATION = 1_000_000;

    @Override
    public void onCreate() {
        super.onCreate();
        showNotification();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        showNotification();
        // If Android stops the app, the call is over: don't come back.
        return START_NOT_STICKY;
    }

    private void showNotification() {
        NotificationManager manager = getSystemService(NotificationManager.class);
        if (manager != null && manager.getNotificationChannel(CHANNEL) == null) {
            NotificationChannel channel = new NotificationChannel(
                    CHANNEL, "Calls", NotificationManager.IMPORTANCE_LOW);
            channel.setDescription("Shown while you're in a call");
            manager.createNotificationChannel(channel);
        }
        Intent open = new Intent(this, CampfireActivity.class);
        open.addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP);
        PendingIntent tap = PendingIntent.getActivity(this, 0, open, PendingIntent.FLAG_IMMUTABLE);
        Notification notification = new Notification.Builder(this, CHANNEL)
                .setSmallIcon(getResources().getIdentifier("ic_notification", "drawable", getPackageName()))
                .setContentTitle("In a call")
                .setContentText("Tap to go back to Campfire.")
                .setOngoing(true)
                .setContentIntent(tap)
                .build();
        try {
            if (Build.VERSION.SDK_INT >= 30) {
                startForeground(NOTIFICATION, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE);
            } else {
                startForeground(NOTIFICATION, notification);
            }
        } catch (Exception e) {
            // Not allowed right now (no microphone permission, or started
            // from the background): give up quietly.
            stopSelf();
        }
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
