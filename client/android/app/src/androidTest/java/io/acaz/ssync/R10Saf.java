package io.acaz.ssync;

import android.database.Cursor;
import android.database.MatrixCursor;
import android.os.CancellationSignal;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.ParcelFileDescriptor;
import android.os.ProxyFileDescriptorCallback;
import android.os.SystemClock;
import android.os.storage.StorageManager;
import android.provider.DocumentsContract.Document;
import android.provider.DocumentsContract.Root;
import android.provider.DocumentsProvider;
import android.system.ErrnoException;
import android.system.OsConstants;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.RandomAccessFile;
import java.io.UncheckedIOException;
import java.nio.file.Files;
import java.util.HashMap;
import java.util.Map;
import java.util.UUID;

/** Two independent picker roots, with document identity, payload and faults on disk. */
public final class R10Saf extends DocumentsProvider {
    private static final String[] DOCS = { Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME,
        Document.COLUMN_MIME_TYPE, Document.COLUMN_FLAGS, Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED };
    private static final String[] ROOTS = { Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE,
        Root.COLUMN_FLAGS, Root.COLUMN_MIME_TYPES, Root.COLUMN_AVAILABLE_BYTES };
    private Handler io;

    @Override public boolean onCreate() {
        HandlerThread thread = new HandlerThread("r10-saf-writes");
        thread.start();
        io = new Handler(thread.getLooper());
        return true;
    }

    private File base() { return R10Disk.base(getContext()); }
    private static void row(MatrixCursor cursor, Map<String, Object> values) {
        String[] names = cursor.getColumnNames();
        Object[] row = new Object[names.length];
        for (int i = 0; i < names.length; i++) row[i] = values.get(names[i]);
        cursor.addRow(row);
    }

    @Override public Cursor queryRoots(String[] projection) {
        MatrixCursor c = new MatrixCursor(projection == null ? ROOTS : projection);
        R10Disk.event(base(), "query-roots");
        R10Disk.roots.forEach((id, title) -> row(c, Map.of(Root.COLUMN_ROOT_ID, id,
            Root.COLUMN_DOCUMENT_ID, id, Root.COLUMN_TITLE, title, Root.COLUMN_MIME_TYPES, "*/*",
            Root.COLUMN_AVAILABLE_BYTES, base().getUsableSpace(),
            Root.COLUMN_FLAGS, Root.FLAG_SUPPORTS_CREATE | Root.FLAG_LOCAL_ONLY | Root.FLAG_SUPPORTS_IS_CHILD)));
        return c;
    }

    private void addDocument(MatrixCursor c, String id) throws FileNotFoundException {
        boolean dir = R10Disk.roots.containsKey(id);
        File e = dir ? null : R10Disk.entry(base(), id);
        Map<String, Object> values = new HashMap<>();
        try {
            values.put(Document.COLUMN_DOCUMENT_ID, id);
            values.put(Document.COLUMN_DISPLAY_NAME, dir ? R10Disk.roots.get(id) : R10Disk.text(new File(e, "label")));
            values.put(Document.COLUMN_MIME_TYPE, dir ? Document.MIME_TYPE_DIR : R10Disk.text(new File(e, "mime")));
            values.put(Document.COLUMN_FLAGS, dir ? Document.FLAG_DIR_SUPPORTS_CREATE : Document.FLAG_SUPPORTS_WRITE | Document.FLAG_SUPPORTS_DELETE);
            values.put(Document.COLUMN_SIZE, dir ? null : new File(e, "bytes").length());
            values.put(Document.COLUMN_LAST_MODIFIED, 0L);
            row(c, values);
        } catch (IOException ex) { throw new UncheckedIOException(ex); }
    }

    @Override public Cursor queryDocument(String id, String[] projection) {
        MatrixCursor c = new MatrixCursor(projection == null ? DOCS : projection);
        try { addDocument(c, id); }
        catch (FileNotFoundException ex) { R10Disk.event(base(), "missing " + id); }
        return c;
    }

    @Override public Cursor queryChildDocuments(String parent, String[] projection, String sortOrder) throws FileNotFoundException {
        if (!R10Disk.roots.containsKey(parent)) throw new FileNotFoundException(parent);
        MatrixCursor c = new MatrixCursor(projection == null ? DOCS : projection);
        for (File e : R10Disk.entries(base(), parent)) addDocument(c, parent + "/" + e.getName());
        return c;
    }

    @Override public boolean isChildDocument(String parent, String id) {
        return R10Disk.roots.containsKey(parent) && id.startsWith(parent + "/");
    }

    @Override public synchronized String createDocument(String parent, String mime, String name) {
        if (!R10Disk.roots.containsKey(parent) || Document.MIME_TYPE_DIR.equals(mime)) throw new IllegalArgumentException();
        File base = base();
        String id = parent + "/" + UUID.randomUUID();
        File e = new File(base, id);
        try {
            for (File prior : R10Disk.entries(base, parent)) {
                if (name.equals(R10Disk.text(new File(prior, "label")))) throw new IllegalStateException("Duplicate R10 document");
            }
            if (!e.mkdirs()) throw new IOException("Could not create R10 document");
            R10Disk.write(new File(e, "label"), name);
            R10Disk.write(new File(e, "mime"), mime);
            Files.createFile(new File(e, "bytes").toPath());
            R10Disk.event(base, "create " + id + " " + name);
            awaitReply(base, "park-create", name, id, 0);
            return id;
        } catch (IOException ex) { throw new UncheckedIOException(ex); }
    }

    private void awaitReply(File base, String fault, String label, String id, long size) throws IOException {
        File park = R10Disk.fault(base, fault);
        if (!label.equals(R10Disk.text(park))) return;
        R10Disk.event(base, fault + " " + id + " " + size);
        long deadline = SystemClock.elapsedRealtime() + 180_000;
        while (park.exists() && SystemClock.elapsedRealtime() < deadline) SystemClock.sleep(50);
        if (park.exists()) throw new IOException("R10 reply barrier timeout: " + fault);
    }

    @Override public void deleteDocument(String id) throws FileNotFoundException {
        File base = base();
        File e = R10Disk.entry(base, id);
        try {
            if (id.substring(0, 1).equals(R10Disk.text(R10Disk.fault(base, "deny")))) {
                R10Disk.event(base, "deny " + id);
                throw new SecurityException("R10 test delete denied");
            }
            R10Disk.remove(e);
            R10Disk.event(base, "delete " + id);
        } catch (IOException ex) { throw new UncheckedIOException(ex); }
    }

    @Override public ParcelFileDescriptor openDocument(String id, String mode, CancellationSignal signal) throws FileNotFoundException {
        File base = base();
        File e = R10Disk.entry(base, id);
        File bytes = new File(e, "bytes");
        if (mode.equals("r")) {
            try {
                R10Disk.event(base, "read " + id);
                String label = R10Disk.text(new File(e, "label"));
                if (!label.equals(R10Disk.text(R10Disk.fault(base, "park-readback")))) {
                    return ParcelFileDescriptor.open(bytes, ParcelFileDescriptor.MODE_READ_ONLY);
                }
                ParcelFileDescriptor[] pipe = ParcelFileDescriptor.createReliablePipe();
                new Thread(() -> {
                    try {
                        var output = new ParcelFileDescriptor.AutoCloseOutputStream(pipe[1]);
                        long sent = Files.copy(bytes.toPath(), output);
                        // All bytes have been sent, but verification cannot see EOF until release.
                        awaitReply(base, "park-readback", label, id, sent);
                        output.close();
                    } catch (IOException ex) {
                        try { pipe[1].closeWithError("R10 readback interrupted"); } catch (IOException ignored) {}
                    }
                }, "r10-readback-reply").start();
                return pipe[0];
            } catch (IOException ex) { throw new UncheckedIOException(ex); }
        }
        if (!mode.equals("w") && !mode.equals("wt")) throw new IllegalArgumentException(mode);
        try {
            R10Disk.event(base, "write " + id);
            try (RandomAccessFile file = new RandomAccessFile(bytes, "rw")) { file.setLength(0); }
            String label = java.util.Objects.requireNonNull(R10Disk.text(new File(e, "label")));
            StorageManager storage = getContext().getSystemService(StorageManager.class);
            return storage.openProxyFileDescriptor(ParcelFileDescriptor.MODE_WRITE_ONLY, new ProxyFileDescriptorCallback() {
                @Override public long onGetSize() { return bytes.length(); }
                @Override public void onFsync() {}
                @Override public void onRelease() {}
                @Override public int onWrite(long offset, int size, byte[] data) throws ErrnoException {
                    try {
                        if (label.equals(R10Disk.text(R10Disk.fault(base, "space")))) {
                            R10Disk.event(base, "enospc " + id + " " + offset);
                            throw new ErrnoException("r10 disk quota", OsConstants.ENOSPC);
                        }
                        try (RandomAccessFile file = new RandomAccessFile(bytes, "rw")) {
                            file.seek(offset);
                            file.write(data, 0, size);
                            file.getFD().sync();
                        }
                        File park = R10Disk.fault(base, "park");
                        if (label.equals(R10Disk.text(park))) {
                            R10Disk.event(base, "park " + id + " " + bytes.length());
                            long deadline = SystemClock.elapsedRealtime() + 120_000;
                            while (park.exists() && SystemClock.elapsedRealtime() < deadline) SystemClock.sleep(50);
                            if (park.exists()) throw new ErrnoException("r10 barrier timeout", OsConstants.EIO);
                        }
                        return size;
                    } catch (IOException ex) { throw new ErrnoException("r10 fixture disk", OsConstants.EIO, ex); }
                }
            }, io);
        } catch (IOException ex) { throw new UncheckedIOException(ex); }
    }
}
