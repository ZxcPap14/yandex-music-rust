package ru.zxcpap14.musicrust;

import android.content.Context;
import android.content.Intent;
import android.net.Uri;

/** Запуск системного установщика для APK из cache/updates (его отдаёт ApkProvider). */
public final class Updater {
    private Updater() {}

    public static boolean installApk(Context ctx, String path) {
        if (ctx == null || path == null) {
            return false;
        }
        int cut = Math.max(path.lastIndexOf('/'), path.lastIndexOf('\\'));
        String name = path.substring(cut + 1);
        if (name.isEmpty()) {
            return false;
        }
        Uri uri = Uri.parse("content://" + ApkProvider.AUTHORITY + "/" + Uri.encode(name));
        Intent intent = new Intent(Intent.ACTION_VIEW)
                .setDataAndType(uri, "application/vnd.android.package-archive")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
        try {
            ctx.startActivity(intent);
            return true;
        } catch (Exception e) {
            return false;
        }
    }
}
