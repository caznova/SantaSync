package io.acaz.ssync;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.Context;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.net.Uri;
import android.os.Binder;
import android.os.Bundle;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.RandomAccessFile;
import java.io.UncheckedIOException;
import java.nio.file.Files;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.ArrayList;
import java.util.Objects;

/** Shell and target-app controls on the disposable test APK only. No reset or access to the journal. */
public final class R10SafControl extends ContentProvider {
    @Override public boolean onCreate() { return true; }

    @Override public Bundle call(String method, String arg, Bundle extras) {
        Context context = getContext();
        try {
            int caller = Binder.getCallingUid();
            if (caller != 2000 && caller != context.getPackageManager().getApplicationInfo("io.acaz.ssync", 0).uid) {
                throw new SecurityException("Unexpected caller");
            }
            File base = R10Disk.base(context);
            Bundle result = new Bundle();
            switch (method) {
                case "space", "deny", "park", "park-create", "park-readback", "ack" -> {
                    File fault = R10Disk.fault(base, method);
                    if (arg == null || arg.equals("clear")) Files.deleteIfExists(fault.toPath());
                    else R10Disk.write(fault, arg);
                }
                case "acked" -> result.putBoolean("acked", Objects.requireNonNull(arg).equals(R10Disk.text(R10Disk.fault(base, "ack"))));
                case "events" -> result.putString("events", Objects.toString(R10Disk.text(new File(base, "events")), ""));
                case "digest" -> {
                    File bytes = new File(R10Disk.entry(base, arg), "bytes");
                    MessageDigest sha = MessageDigest.getInstance("SHA-256");
                    try (InputStream input = Files.newInputStream(bytes.toPath())) {
                        byte[] buffer = new byte[65536];
                        for (int n; (n = input.read(buffer)) >= 0;) sha.update(buffer, 0, n);
                    }
                    result.putLong("size", bytes.length());
                    result.putByteArray("sha", sha.digest());
                }
                case "inventory" -> {
                    ArrayList<String> ids = new ArrayList<>();
                    for (File e : R10Disk.entries(base, arg)) ids.add(arg + "/" + e.getName());
                    result.putStringArrayList("ids", ids);
                }
                case "revoke" -> {
                    if (arg == null || !R10Disk.roots.containsKey(arg)) throw new IllegalArgumentException();
                    context.revokeUriPermission(R10Disk.tree(arg), R10Disk.RW);
                    R10Disk.event(base, "revoke " + arg);
                }
                case "corrupt", "remove" -> {
                    File entry = R10Disk.entry(base, arg);
                    if (method.equals("remove")) R10Disk.remove(entry);
                    else try (RandomAccessFile file = new RandomAccessFile(new File(entry, "bytes"), "rw")) {
                        int first = file.readUnsignedByte();
                        file.seek(0);
                        file.write(first ^ 0xff);
                        file.getFD().sync();
                    }
                    R10Disk.event(base, method + " " + arg);
                }
                default -> throw new IllegalArgumentException("Unknown R10 control");
            }
            return result;
        } catch (IOException e) { throw new UncheckedIOException(e); }
        catch (PackageManager.NameNotFoundException | NoSuchAlgorithmException e) { throw new IllegalStateException(e); }
    }
    @Override public Uri insert(Uri uri, ContentValues values) { throw new UnsupportedOperationException(); }
    @Override public int delete(Uri uri, String selection, String[] args) { throw new UnsupportedOperationException(); }
    @Override public int update(Uri uri, ContentValues values, String selection, String[] args) { throw new UnsupportedOperationException(); }
    @Override public String getType(Uri uri) { return null; }
    @Override public Cursor query(Uri uri, String[] projection, String selection, String[] args, String order) { return null; }
}
