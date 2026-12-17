package io.acaz.ssync;

import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.provider.DocumentsContract;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.nio.file.Files;
import java.nio.file.StandardOpenOption;
import java.util.Arrays;
import java.util.Comparator;
import java.util.Map;

// The separate test-APK process cannot load Kotlin runtime classes from the target APK.
final class R10Disk {
    static final String AUTHORITY = "io.acaz.ssync.test.r10";
    static final String CONTROL = AUTHORITY + ".control";
    static final int RW = Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION;
    static final Map<String, String> roots = Map.of("a", "R10 First Tree", "b", "R10 Second Tree");

    static File base(Context context) {
        File dir = new File(context.getFilesDir(), "r10-saf");
        if (!dir.isDirectory() && !dir.mkdirs() && !dir.isDirectory()) throw new IllegalStateException("R10 disk unavailable");
        return dir;
    }

    static Uri tree(String root) { return DocumentsContract.buildTreeDocumentUri(AUTHORITY, root); }

    static File[] entries(File base, String root) {
        if (root == null || !roots.containsKey(root)) throw new IllegalArgumentException("Unknown root");
        File[] entries = new File(base, root).listFiles(File::isDirectory);
        if (entries == null) return new File[0];
        Arrays.sort(entries, Comparator.comparing(File::getName));
        return entries;
    }

    static File entry(File base, String id) throws FileNotFoundException {
        if (id == null || !id.matches("[ab]/[a-f0-9-]{36}")) throw new FileNotFoundException(id);
        File e = new File(base, id);
        if (!e.isDirectory()) throw new FileNotFoundException(id);
        return e;
    }

    static void remove(File directory) throws IOException {
        for (File file : java.util.Objects.requireNonNull(directory.listFiles())) Files.delete(file.toPath());
        Files.delete(directory.toPath());
    }

    static synchronized void event(File base, String event) {
        try {
            Files.write(new File(base, "events").toPath(), (event + "\n").getBytes(java.nio.charset.StandardCharsets.UTF_8),
                StandardOpenOption.CREATE, StandardOpenOption.APPEND);
        } catch (IOException e) { throw new UncheckedIOException(e); }
    }

    static File fault(File base, String name) { return new File(base, "fault-" + name); }
    static String text(File path) throws IOException {
        try { return new String(Files.readAllBytes(path.toPath()), java.nio.charset.StandardCharsets.UTF_8); }
        catch (java.nio.file.NoSuchFileException e) { return null; }
    }
    static void write(File path, String value) throws IOException {
        Files.write(path.toPath(), value.getBytes(java.nio.charset.StandardCharsets.UTF_8));
    }
}
