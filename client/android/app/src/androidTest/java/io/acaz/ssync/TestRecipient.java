package io.acaz.ssync;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.database.Cursor;
import android.net.Uri;
import android.os.Binder;
import android.os.Bundle;
import android.os.ParcelFileDescriptor;
import android.system.Os;
import java.io.FileNotFoundException;
import java.nio.file.Files;
import java.nio.file.Path;

/** An independent UID. The instrumentation APK gets Kotlin from the target only when it runs
 * as instrumentation; components running in this recipient process use the framework alone. */
public final class TestRecipient extends ContentProvider {
    private ParcelFileDescriptor held;
    @Override public boolean onCreate() { return true; }
    @Override public synchronized Bundle call(String method, String arg, Bundle extras) {
        if (!"io.acaz.ssync".equals(getCallingPackage())) throw new SecurityException();
        long identity = Binder.clearCallingIdentity();
        try {
            Bundle answer = new Bundle();
            answer.putInt("uid", android.os.Process.myUid());
            boolean ok = false;
            try {
                Uri uri = Uri.parse(arg);
                if (!"io.acaz.ssync.files".equals(uri.getAuthority())) throw new IllegalArgumentException();
                Path saved = getContext().getCacheDir().toPath().resolve("grant");
                switch (method) {
                    case "open":
                        if (held != null) held.close();
                        held = getContext().getContentResolver().openFileDescriptor(uri, "r");
                        ok = held != null; break;
                    case "seek": ok = Os.pread(held.getFileDescriptor(), new byte[1], 0, 1, extras.getLong("offset")) == 1; break;
                    case "write":
                        try (ParcelFileDescriptor fd = getContext().getContentResolver().openFileDescriptor(uri, "rw")) { ok = fd != null; }
                        break;
                    case "close": if (held != null) held.close(); held = null; ok = true; break;
                    case "remember": Files.write(saved, uri.toString().getBytes(java.nio.charset.StandardCharsets.UTF_8)); ok = true; break;
                    case "remembered":
                        answer.putString("uri", new String(Files.readAllBytes(saved), java.nio.charset.StandardCharsets.UTF_8)); ok = true; break;
                    case "reopenAfterRestart":
                        Uri old = Uri.parse(new String(Files.readAllBytes(saved), java.nio.charset.StandardCharsets.UTF_8));
                        Files.delete(saved);
                        if (!uri.getAuthority().equals(old.getAuthority()) || old.getPathSegments().size() != 1) break;
                        answer.putBoolean("hadReadPermission", getContext().checkUriPermission(old,
                                android.os.Process.myPid(), android.os.Process.myUid(), android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION)
                                == android.content.pm.PackageManager.PERMISSION_GRANTED);
                        try (ParcelFileDescriptor fd = getContext().getContentResolver().openFileDescriptor(old, "r")) { ok = false; }
                        catch (FileNotFoundException revoked) { ok = true; }
                        break;
                }
            } catch (Exception unavailable) { ok = false; }
            answer.putBoolean("ok", ok);
            return answer;
        } finally { Binder.restoreCallingIdentity(identity); }
    }
    @Override public String getType(Uri uri) { return null; }
    @Override public Cursor query(Uri uri, String[] projection, String selection, String[] args, String order) { return null; }
    @Override public Uri insert(Uri uri, ContentValues values) { throw new UnsupportedOperationException(); }
    @Override public int delete(Uri uri, String selection, String[] args) { throw new UnsupportedOperationException(); }
    @Override public int update(Uri uri, ContentValues values, String selection, String[] args) { throw new UnsupportedOperationException(); }
}
