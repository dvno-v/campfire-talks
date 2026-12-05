package dev.campfire.app;

import android.Manifest;
import android.app.NativeActivity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ContentValues;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.provider.MediaStore;
import android.provider.OpenableColumns;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.concurrent.FutureTask;

/**
 * The Rust app runs inside NativeActivity. These methods are what it can't
 * do from native code alone; Rust calls them over JNI and polls for results,
 * so nothing here calls back into Rust.
 */
public class CampfireActivity extends NativeActivity {
    private static final int PICK_IMAGE = 1;
    private static final int ASK_NOTIFICATIONS = 2;
    private static final int ASK_MICROPHONE = 3;
    /** Uploads are limited to 16 MB; read one byte more to notice bigger files. */
    private static final int PICK_LIMIT = 16 * 1024 * 1024 + 1;
    private static final String CHANNEL = "messages";

    private volatile String pendingLink;
    private volatile boolean picking;
    private volatile byte[] pickedBytes;
    private volatile String pickedName;
    private volatile boolean askingMicrophone;
    private int nextNotification = 1;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        takeIntent(getIntent());
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        takeIntent(intent);
    }

    private void takeIntent(Intent intent) {
        if (intent != null && Intent.ACTION_VIEW.equals(intent.getAction()) && intent.getData() != null) {
            pendingLink = intent.getDataString();
        }
    }

    /** An invite link the app was opened with, once. */
    public String takeLink() {
        String link = pendingLink;
        pendingLink = null;
        return link;
    }

    private <T> T onUiThread(java.util.concurrent.Callable<T> work) {
        FutureTask<T> task = new FutureTask<>(work);
        runOnUiThread(task);
        try {
            return task.get();
        } catch (Exception e) {
            return null;
        }
    }

    public void copyText(String text) {
        runOnUiThread(() -> {
            ClipboardManager clipboard = getSystemService(ClipboardManager.class);
            if (clipboard != null) {
                clipboard.setPrimaryClip(ClipData.newPlainText("Campfire", text));
            }
        });
    }

    public String pasteText() {
        return onUiThread(() -> {
            ClipboardManager clipboard = getSystemService(ClipboardManager.class);
            if (clipboard == null || !clipboard.hasPrimaryClip()) {
                return null;
            }
            ClipData clip = clipboard.getPrimaryClip();
            if (clip == null || clip.getItemCount() == 0) {
                return null;
            }
            CharSequence text = clip.getItemAt(0).coerceToText(this);
            return text == null ? null : text.toString();
        });
    }

    public void openLink(String url) {
        if (!url.startsWith("https://") && !url.startsWith("http://")) {
            return;
        }
        Intent intent = new Intent(Intent.ACTION_VIEW, Uri.parse(url));
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            startActivity(intent);
        } catch (Exception e) {
            // No browser installed.
        }
    }

    /** Ask once for permission to show notifications (Android 13 and later). */
    public void askForNotifications() {
        if (Build.VERSION.SDK_INT >= 33
                && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            runOnUiThread(() -> requestPermissions(
                    new String[] {Manifest.permission.POST_NOTIFICATIONS}, ASK_NOTIFICATIONS));
        }
    }

    /** Ask for the microphone before joining a call. Poll microphoneAnswered() for the answer. */
    public void askForMicrophone() {
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
            askingMicrophone = true;
            runOnUiThread(() -> requestPermissions(
                    new String[] {Manifest.permission.RECORD_AUDIO}, ASK_MICROPHONE));
        }
    }

    public boolean microphoneAnswered() {
        return !askingMicrophone;
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(requestCode, permissions, results);
        if (requestCode == ASK_MICROPHONE) {
            askingMicrophone = false;
        }
    }

    public void notify(String title, String text) {
        NotificationManager manager = getSystemService(NotificationManager.class);
        if (manager == null) {
            return;
        }
        if (manager.getNotificationChannel(CHANNEL) == null) {
            NotificationChannel channel = new NotificationChannel(
                    CHANNEL, "Messages", NotificationManager.IMPORTANCE_HIGH);
            channel.setDescription("New messages while Campfire is open");
            manager.createNotificationChannel(channel);
        }
        Intent open = new Intent(this, CampfireActivity.class);
        open.addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP);
        PendingIntent tap = PendingIntent.getActivity(this, 0, open, PendingIntent.FLAG_IMMUTABLE);
        Notification notification = new Notification.Builder(this, CHANNEL)
                .setSmallIcon(getResources().getIdentifier("ic_notification", "drawable", getPackageName()))
                .setContentTitle(title)
                .setContentText(text)
                .setStyle(new Notification.BigTextStyle().bigText(text))
                .setAutoCancel(true)
                .setContentIntent(tap)
                .build();
        try {
            manager.notify(nextNotification++, notification);
        } catch (SecurityException e) {
            // Notifications are switched off for the app.
        }
    }

    /** Open the system photo picker. Poll pickFinished() for the result. */
    public void pickImage(boolean onlyGifs) {
        pickedBytes = null;
        pickedName = null;
        picking = true;
        Intent intent = new Intent(Intent.ACTION_GET_CONTENT);
        intent.setType(onlyGifs ? "image/gif" : "image/*");
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        runOnUiThread(() -> {
            try {
                startActivityForResult(Intent.createChooser(intent, "Choose an image"), PICK_IMAGE);
            } catch (Exception e) {
                picking = false;
            }
        });
    }

    @Override
    protected void onActivityResult(int request, int result, Intent data) {
        if (request != PICK_IMAGE) {
            super.onActivityResult(request, result, data);
            return;
        }
        if (result != RESULT_OK || data == null || data.getData() == null) {
            picking = false;
            return;
        }
        Uri uri = data.getData();
        // Reading can be slow (cloud photos), so keep it off the UI thread.
        new Thread(() -> {
            pickedName = displayName(uri);
            try (InputStream in = getContentResolver().openInputStream(uri)) {
                ByteArrayOutputStream out = new ByteArrayOutputStream();
                byte[] buffer = new byte[64 * 1024];
                int read;
                while (in != null && (read = in.read(buffer)) > 0 && out.size() < PICK_LIMIT) {
                    out.write(buffer, 0, read);
                }
                pickedBytes = out.toByteArray();
            } catch (Exception e) {
                pickedBytes = null;
            }
            picking = false;
        }).start();
    }

    private String displayName(Uri uri) {
        try (Cursor cursor = getContentResolver().query(
                uri, new String[] {OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) {
                return cursor.getString(0);
            }
        } catch (Exception e) {
            // Fall through to a generic name.
        }
        return "image";
    }

    public boolean pickFinished() {
        return !picking;
    }

    public byte[] takePickedBytes() {
        byte[] bytes = pickedBytes;
        pickedBytes = null;
        return bytes;
    }

    public String takePickedName() {
        return pickedName;
    }

    /** Save a file where people find it. Returns where it went, or null. */
    public String saveToDownloads(String name, String mime, byte[] bytes) {
        try {
            if (Build.VERSION.SDK_INT >= 29) {
                ContentValues values = new ContentValues();
                values.put(MediaStore.MediaColumns.DISPLAY_NAME, name);
                values.put(MediaStore.MediaColumns.MIME_TYPE, mime);
                values.put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/Campfire");
                Uri uri = getContentResolver().insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values);
                if (uri == null) {
                    return null;
                }
                try (OutputStream out = getContentResolver().openOutputStream(uri)) {
                    out.write(bytes);
                }
                return "Downloads/Campfire/" + name;
            }
            // Older Android: the app's own Downloads folder needs no permission.
            File folder = getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS);
            if (folder == null) {
                return null;
            }
            File file = new File(folder, name);
            try (OutputStream out = new FileOutputStream(file)) {
                out.write(bytes);
            }
            return file.getAbsolutePath();
        } catch (Exception e) {
            return null;
        }
    }
}
