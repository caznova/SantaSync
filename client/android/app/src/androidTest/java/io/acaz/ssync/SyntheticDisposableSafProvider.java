package io.acaz.ssync;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.res.AssetFileDescriptor;
import android.content.Context;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.ParcelFileDescriptor;
import android.os.Process;
import android.os.ProxyFileDescriptorCallback;
import android.os.storage.StorageManager;
import android.util.Log;
import android.provider.DocumentsContract;
import android.provider.DocumentsProvider;
import android.provider.DocumentsContract.Document;
import android.provider.DocumentsContract.Root;
import android.os.CancellationSignal;
import android.system.ErrnoException;
import android.system.OsConstants;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;

/**
 * In-memory synthetic disposable SAF ContentProvider for device regression testing.
 * Implements DocumentsContract URI/call semantics without requiring MANAGE_DOCUMENTS
 * or touching host disk; supports injected mid-write ENOSPC, unknown existing destinations,
 * and wrong same-length data.
 *
 * Written in Java so the instrumentation provider process (io.acaz.ssync.test) has zero
 * Kotlin runtime dependency when launched standalone by ActivityManager.
 */
public class SyntheticDisposableSafProvider extends DocumentsProvider {

    public static final String AUTHORITY = "io.acaz.ssync.test.saf";
    public static final String ROOT_DOC_ID = "root";

    public static final class Node {
        public final String docId;
        public final String parentId;
        public final String name;
        public final String mimeType;
        public volatile byte[] data;
        public volatile long lastModified;

        public Node(String docId, String parentId, String name, String mimeType, byte[] data) {
            this.docId = docId;
            this.parentId = parentId;
            this.name = name;
            this.mimeType = mimeType;
            this.data = data != null ? data : new byte[0];
            this.lastModified = System.currentTimeMillis();
        }

        public boolean isDirectory() {
            return Document.MIME_TYPE_DIR.equals(mimeType);
        }
    }

    /**
     * A projected child listing cursor that counts its own open/close, so a walk that drops a
     * staged tail can be shown to release every provider cursor it opened (cleanup, no leak).
     */
    private static final class CountingCursor extends MatrixCursor {
        private final AtomicBoolean closed = new AtomicBoolean(false);

        CountingCursor(String[] cols) {
            super(cols);
            childCursorsOpened.incrementAndGet();
        }

        @Override
        public void close() {
            if (closed.compareAndSet(false, true)) childCursorsClosed.incrementAndGet();
            super.close();
        }
    }

    private static final ConcurrentHashMap<String, Node> nodes = new ConcurrentHashMap<>();
    private static final AtomicInteger idSeq = new AtomicInteger(1);
    public static final AtomicLong enospcAfterBytes = new AtomicLong(-1L);
    /** When set, android:deleteDocument refuses (DocumentsContract.deleteDocument returns false). */
    public static final AtomicBoolean deleteDenied = new AtomicBoolean(false);
    /** Simulates a provider dying after unlink but before the delete reply is durably journaled. */
    public static final AtomicBoolean deleteAfterEffectFailure = new AtomicBoolean(false);
    /** When set, query() throws to simulate transient provider query failure. */
    public static final AtomicBoolean queryFailure = new AtomicBoolean(false);
    public static final AtomicBoolean failNextQueryAfterAncestry = new AtomicBoolean(false);
    public static final AtomicInteger successfulAncestryChecks = new AtomicInteger(0);
    public static final AtomicInteger documentQueries = new AtomicInteger(0);
    public static final AtomicInteger failedDocumentQueries = new AtomicInteger(0);
    public static final AtomicInteger emptyDocumentQueries = new AtomicInteger(0);
    public static final AtomicInteger childQueries = new AtomicInteger(0);
    public static final AtomicInteger emptyChildQueries = new AtomicInteger(0);
    /** Close accounting for projected child cursors, so a dropped tail can be shown to release them. */
    public static final AtomicInteger childCursorsOpened = new AtomicInteger(0);
    public static final AtomicInteger childCursorsClosed = new AtomicInteger(0);
    /** Handoff marker so an app-process death can be verified and resumed by a later run. */
    public static final ConcurrentHashMap<String, String> killHandoff = new ConcurrentHashMap<>();

    private static final HandlerThread handlerThread;
    private static final Handler proxyHandler;

    static {
        handlerThread = new HandlerThread("SyntheticSafProxy");
        handlerThread.start();
        proxyHandler = new Handler(handlerThread.getLooper());
    }

    public static void reset() {
        nodes.clear();
        idSeq.set(1);
        enospcAfterBytes.set(-1L);
        deleteDenied.set(false);
        deleteAfterEffectFailure.set(false);
        queryFailure.set(false);
        failNextQueryAfterAncestry.set(false);
        successfulAncestryChecks.set(0);
        documentQueries.set(0);
        failedDocumentQueries.set(0);
        emptyDocumentQueries.set(0);
        childQueries.set(0);
        emptyChildQueries.set(0);
        childCursorsOpened.set(0);
        childCursorsClosed.set(0);
        nodes.put(ROOT_DOC_ID, new Node(ROOT_DOC_ID, null, "SyntheticRoot", Document.MIME_TYPE_DIR, new byte[0]));
    }

    private static void persistHandoffLocked() {
        try {
            Context ctx = providerContext;
            if (ctx == null) return;
            StringBuilder sb = new StringBuilder();
            for (ConcurrentHashMap.Entry<String, String> e : killHandoff.entrySet()) {
                sb.append(e.getKey()).append('=').append(e.getValue()).append('\n');
            }
            File f = new File(ctx.getFilesDir(), "ssync_kill_handoff.properties");
            java.io.FileWriter w = new java.io.FileWriter(f);
            w.write(sb.toString());
            w.close();
        } catch (IOException ignored) {
        }
    }

    private static void loadHandoffFromDisk() {
        try {
            Context ctx = providerContext;
            if (ctx == null) return;
            File f = new File(ctx.getFilesDir(), "ssync_kill_handoff.properties");
            if (!f.isFile()) return;
            for (String line : new String(java.nio.file.Files.readAllBytes(f.toPath()), "UTF-8").split("\n")) {
                int eq = line.indexOf('=');
                if (eq > 0) killHandoff.putIfAbsent(line.substring(0, eq), line.substring(eq + 1));
            }
        } catch (Exception ignored) {
        }
    }

    private static volatile Context providerContext;

    public static Uri treeUri() {
        return DocumentsContract.buildTreeDocumentUri(AUTHORITY, ROOT_DOC_ID);
    }

    public static Uri docUri(String docId) {
        return DocumentsContract.buildDocumentUri(AUTHORITY, docId);
    }

    public static String seedFile(String parentDocId, String name, byte[] bytes, String mimeType) {
        String docId = "doc_" + idSeq.getAndIncrement();
        nodes.put(docId, new Node(docId, parentDocId, name, mimeType, Arrays.copyOf(bytes, bytes.length)));
        return docId;
    }

    public static String seedFile(String parentDocId, String name, byte[] bytes) {
        return seedFile(parentDocId, name, bytes, "application/octet-stream");
    }

    public static String seedFile(String name, byte[] bytes) {
        return seedFile(ROOT_DOC_ID, name, bytes, "application/octet-stream");
    }

    public static String seedWrongSameLength(String parentDocId, String name, int length, byte fillByte) {
        byte[] data = new byte[length];
        Arrays.fill(data, fillByte);
        return seedFile(parentDocId, name, data);
    }

    public static String seedWrongSameLength(String name, int length, byte fillByte) {
        return seedWrongSameLength(ROOT_DOC_ID, name, length, fillByte);
    }

    public static String seedWrongSameLength(String name, int length) {
        return seedWrongSameLength(ROOT_DOC_ID, name, length, (byte) 0x5A);
    }

    public static List<String> listChildNames(String parentDocId) {
        List<String> names = new ArrayList<>();
        for (Node n : nodes.values()) {
            if (parentDocId.equals(n.parentId)) {
                names.add(n.name);
            }
        }
        Collections.sort(names);
        return names;
    }

    public static List<String> listChildNames() {
        return listChildNames(ROOT_DOC_ID);
    }

    @Override
    public Cursor queryRoots(String[] projection) {
        String[] cols = projection != null ? projection : new String[] {
                Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE, Root.COLUMN_FLAGS,
                Root.COLUMN_MIME_TYPES, Root.COLUMN_AVAILABLE_BYTES
        };
        MatrixCursor cursor = new MatrixCursor(cols);
        MatrixCursor.RowBuilder row = cursor.newRow();
        for (String col : cols) {
            if (Root.COLUMN_ROOT_ID.equals(col)) row.add("synthetic");
            else if (Root.COLUMN_DOCUMENT_ID.equals(col)) row.add(ROOT_DOC_ID);
            else if (Root.COLUMN_TITLE.equals(col)) row.add("Synthetic SAF");
            else if (Root.COLUMN_FLAGS.equals(col)) row.add(Root.FLAG_SUPPORTS_CREATE | Root.FLAG_LOCAL_ONLY | Root.FLAG_SUPPORTS_IS_CHILD);
            else if (Root.COLUMN_MIME_TYPES.equals(col)) row.add("*/*");
            else if (Root.COLUMN_AVAILABLE_BYTES.equals(col)) row.add(Long.MAX_VALUE);
            else row.add(null);
        }
        return cursor;
    }

    @Override
    public Cursor queryDocument(String documentId, String[] projection) {
        documentQueries.incrementAndGet();
        if (queryFailure.get()) {
            failedDocumentQueries.incrementAndGet();
            throw new IllegalStateException("synthetic provider query failure");
        }
        String[] cols = projection != null ? projection : new String[] {
                Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME,
                Document.COLUMN_MIME_TYPE, Document.COLUMN_SIZE,
                Document.COLUMN_LAST_MODIFIED, Document.COLUMN_FLAGS
        };
        MatrixCursor cursor = new MatrixCursor(cols);
        Node node = nodes.get(documentId);
        if (node != null) {
            addRow(cursor, cols, node);
        } else {
            emptyDocumentQueries.incrementAndGet();
        }
        return cursor;
    }

    @Override
    public Cursor queryChildDocuments(String parentDocumentId, String[] projection, String sortOrder) {
        childQueries.incrementAndGet();
        if (queryFailure.get()) {
            throw new IllegalStateException("synthetic provider query failure");
        }
        String[] cols = projection != null ? projection : new String[] {
                Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME,
                Document.COLUMN_MIME_TYPE, Document.COLUMN_SIZE,
                Document.COLUMN_LAST_MODIFIED, Document.COLUMN_FLAGS
        };
        MatrixCursor cursor = new CountingCursor(cols);
        int rows = 0;
        for (Node n : nodes.values()) {
            if (parentDocumentId.equals(n.parentId)) {
                addRow(cursor, cols, n);
                rows++;
            }
        }
        if (rows == 0) emptyChildQueries.incrementAndGet();
        return cursor;
    }

    @Override
    public String createDocument(String parentDocumentId, String mimeType, String displayName) throws FileNotFoundException {
        String docId = "doc_" + idSeq.getAndIncrement();
        nodes.put(docId, new Node(docId, parentDocumentId, displayName, mimeType, new byte[0]));
        return docId;
    }

    @Override
    public void deleteDocument(String documentId) throws FileNotFoundException {
        if (deleteDenied.get()) throw new FileNotFoundException("synthetic provider denies deletion");
        nodes.remove(documentId);
        nodes.values().removeIf(n -> documentId.equals(n.parentId));
        if (deleteAfterEffectFailure.compareAndSet(true, false)) {
            throw new IllegalStateException("synthetic provider lost reply after deleting document");
        }
    }

    @Override
    public boolean isChildDocument(String parentDocumentId, String documentId) {
        Node child = nodes.get(documentId);
        String cur = child != null ? child.parentId : null;
        while (cur != null) {
            if (parentDocumentId.equals(cur)) {
                successfulAncestryChecks.incrementAndGet();
                if (failNextQueryAfterAncestry.compareAndSet(true, false)) queryFailure.set(true);
                return true;
            }
            Node parent = nodes.get(cur);
            cur = parent != null ? parent.parentId : null;
        }
        return false;
    }

    @Override
    public String getDocumentType(String documentId) throws FileNotFoundException {
        Node node = nodes.get(documentId);
        if (node == null) throw new FileNotFoundException(documentId);
        return node.mimeType;
    }

    @Override
    public ParcelFileDescriptor openDocument(String documentId, String mode, CancellationSignal signal) throws FileNotFoundException {
        return openDocumentInternal(docUri(documentId), mode);
    }

    @Override
    public boolean onCreate() {
        providerContext = getContext();
        if (nodes.isEmpty()) {
            reset();
        }
        if (killHandoff.isEmpty()) {
            loadHandoffFromDisk();
        }
        return true;
    }



    @Override
    public Bundle call(String method, String arg, Bundle extras) {
        if (method != null && method.startsWith("ssync:")) {
            return handleControlCall(method, arg, extras);
        }
        return super.call(method, arg, extras);
    }

    public static Bundle handleControlCall(String method, String arg, Bundle extras) {
        if ("ssync:reset".equals(method)) {
            reset();
            return new Bundle();
        } else if ("ssync:setEnospc".equals(method)) {
            long v = extras != null ? extras.getLong("bytes", -1L) : -1L;
            enospcAfterBytes.set(v);
            Bundle out = new Bundle();
            out.putLong("bytes", v);
            return out;
        } else if ("ssync:setDeleteDenied".equals(method)) {
            boolean denied = extras != null && extras.getBoolean("denied");
            deleteDenied.set(denied);
            Log.i("SyntheticSaf", "pid=" + Process.myPid() + " setDeleteDenied=" + denied);
            Bundle out = new Bundle();
            out.putBoolean("denied", denied);
            return out;
        } else if ("ssync:failDeleteAfterEffect".equals(method)) {
            deleteAfterEffectFailure.set(true);
            return new Bundle();
        } else if ("ssync:setQueryFailure".equals(method)) {
            boolean fail = extras != null && extras.getBoolean("fail");
            queryFailure.set(fail);
            failNextQueryAfterAncestry.set(false);
            Log.i("SyntheticSaf", "pid=" + Process.myPid() + " setQueryFailure=" + fail);
            Bundle out = new Bundle();
            out.putBoolean("fail", fail);
            return out;
        } else if ("ssync:failNextQueryAfterAncestry".equals(method)) {
            failNextQueryAfterAncestry.set(true);
            return new Bundle();
        } else if ("ssync:seedWrongSameLength".equals(method)) {
            String name = arg != null && !arg.isEmpty() ? arg : (extras != null ? extras.getString("name", "file.bin") : "file.bin");
            int length = extras != null ? extras.getInt("length", 0) : 0;
            int fill = extras != null ? extras.getInt("fill", 0x5A) : 0x5A;
            String parent = extras != null ? extras.getString("parent", ROOT_DOC_ID) : ROOT_DOC_ID;
            byte[] data = new byte[length];
            Arrays.fill(data, (byte) fill);
            String docId = seedFile(parent, name, data);
            Bundle out = new Bundle();
            out.putString("docId", docId);
            out.putParcelable("uri", docUri(docId));
            return out;
        } else if ("ssync:listChildNames".equals(method)) {
            String parent = extras != null ? extras.getString("parent", ROOT_DOC_ID) : ROOT_DOC_ID;
            Bundle out = new Bundle();
            out.putStringArrayList("names", new ArrayList<>(listChildNames(parent)));
            return out;
        } else if ("ssync:docExists".equals(method)) {
            String docId = extras != null ? extras.getString("docId") : null;
            Bundle out = new Bundle();
            out.putBoolean("exists", docId != null && nodes.containsKey(docId));
            return out;
        } else if ("ssync:getStats".equals(method)) {
            Bundle out = new Bundle();
            out.putInt("successfulAncestryChecks", successfulAncestryChecks.get());
            out.putInt("documentQueries", documentQueries.get());
            out.putInt("failedDocumentQueries", failedDocumentQueries.get());
            out.putInt("emptyDocumentQueries", emptyDocumentQueries.get());
            out.putInt("childQueries", childQueries.get());
            out.putInt("emptyChildQueries", emptyChildQueries.get());
            return out;
        } else if ("ssync:seedWide".equals(method)) {
            String parent = extras != null ? extras.getString("parent", ROOT_DOC_ID) : ROOT_DOC_ID;
            int count = extras != null ? extras.getInt("count", 0) : 0;
            String prefix = extras != null ? extras.getString("prefix", "wide-") : "wide-";
            for (int i = 0; i < count; i++) {
                seedFile(parent, String.format("%s%06d.bin", prefix, i), new byte[0]);
            }
            Bundle out = new Bundle();
            out.putInt("count", count);
            return out;
        } else if ("ssync:getCursorStats".equals(method)) {
            Bundle out = new Bundle();
            out.putInt("opened", childCursorsOpened.get());
            out.putInt("closed", childCursorsClosed.get());
            return out;
        } else if ("ssync:resetCursorStats".equals(method)) {
            childCursorsOpened.set(0);
            childCursorsClosed.set(0);
            return new Bundle();
        } else if ("ssync:getMemory".equals(method)) {
            // Provider-process bounds: the wide child MatrixCursor lives here, not in the app.
            Runtime rt = Runtime.getRuntime();
            Bundle out = new Bundle();
            out.putLong("javaUsed", rt.totalMemory() - rt.freeMemory());
            out.putLong("javaTotal", rt.totalMemory());
            out.putLong("nativeHeap", android.os.Debug.getNativeHeapAllocatedSize());
            return out;
        } else if ("ssync:putHandoff".equals(method)) {
            if (extras != null) {
                for (String key : extras.keySet()) {
                    Object v = extras.get(key);
                    if (v instanceof String) killHandoff.put(key, (String) v);
                }
            }
            persistHandoffLocked();
            return new Bundle();
        } else if ("ssync:getHandoff".equals(method)) {
            if (killHandoff.isEmpty()) loadHandoffFromDisk();
            Bundle out = new Bundle();
            for (ConcurrentHashMap.Entry<String, String> e : killHandoff.entrySet()) {
                out.putString(e.getKey(), e.getValue());
            }
            return out;
        } else if ("ssync:waitProcGone".equals(method)) {
            // Runs in the provider (io.acaz.ssync.test) process: same uid as the dead worker's
            // package family, so /proc visibility applies; the app under test cannot see it.
            int pid = extras != null ? extras.getInt("pid", 0) : 0;
            long timeoutMs = extras != null ? extras.getLong("timeoutMs", 10000L) : 10000L;
            long deadline = android.os.SystemClock.elapsedRealtime() + timeoutMs;
            boolean gone = false;
            if (pid > 0) {
                while (android.os.SystemClock.elapsedRealtime() < deadline) {
                    if (!new File("/proc/" + pid).exists()) {
                        gone = true;
                        break;
                    }
                    try {
                        Thread.sleep(100);
                    } catch (InterruptedException ie) {
                        break;
                    }
                }
            }
            Bundle out = new Bundle();
            out.putBoolean("gone", gone);
            return out;
        }
        return null;
    }

    private ParcelFileDescriptor openDocumentInternal(Uri uri, String mode) throws FileNotFoundException {
        String docId = extractDocId(uri);
        Node node = nodes.get(docId);
        if (node == null) {
            throw new FileNotFoundException("Missing doc " + docId);
        }
        Context ctx = getContext();
        if (ctx == null) {
            throw new FileNotFoundException("Missing context");
        }
        StorageManager sm = (StorageManager) ctx.getSystemService(Context.STORAGE_SERVICE);
        final boolean isWrite = mode.contains("w");
        if (isWrite && mode.contains("t")) {
            node.data = new byte[0];
        }
        final ByteArrayOutputStream buf = new ByteArrayOutputStream();
        if (!mode.contains("t")) {
            try {
                buf.write(node.data);
            } catch (IOException ignored) {
            }
        }
        ProxyFileDescriptorCallback callback = new ProxyFileDescriptorCallback() {
            @Override
            public long onGetSize() {
                return isWrite ? buf.size() : node.data.length;
            }

            @Override
            public int onRead(long offset, int size, byte[] data) {
                byte[] src = node.data;
                if (offset >= src.length) return 0;
                int count = (int) Math.min(size, src.length - offset);
                System.arraycopy(src, (int) offset, data, 0, count);
                return count;
            }

            @Override
            public int onWrite(long offset, int size, byte[] data) throws ErrnoException {
                long limit = enospcAfterBytes.get();
                if (limit >= 0 && offset + size > limit) {
                    throw new ErrnoException("onWrite", OsConstants.ENOSPC);
                }
                byte[] current = buf.toByteArray();
                int needed = (int) (offset + size);
                byte[] next;
                if (needed > current.length) {
                    next = new byte[needed];
                    System.arraycopy(current, 0, next, 0, current.length);
                } else {
                    next = current;
                }
                System.arraycopy(data, 0, next, (int) offset, size);
                buf.reset();
                try {
                    buf.write(next);
                } catch (IOException ignored) {
                }
                node.data = next;
                node.lastModified = System.currentTimeMillis();
                return size;
            }

            @Override
            public void onFsync() {
                if (isWrite) {
                    node.data = buf.toByteArray();
                }
            }

            @Override
            public void onRelease() {
                if (isWrite) {
                    node.data = buf.toByteArray();
                }
            }
        };
        try {
            return sm.openProxyFileDescriptor(ParcelFileDescriptor.parseMode(mode), callback, proxyHandler);
        } catch (IOException e) {
            FileNotFoundException fnfe = new FileNotFoundException("openProxyFileDescriptor failed");
            fnfe.initCause(e);
            throw fnfe;
        }
    }

    /** ContentProvider.call cannot declare checked exceptions; throw them the sneaky way. */
    @SuppressWarnings("unchecked")
    private static <T extends Throwable> RuntimeException sneakyThrow(Throwable t) throws T {
        throw (T) t;
    }

    private String extractDocId(Uri uri) {
        List<String> segs = uri.getPathSegments();
        int docIdx = segs.lastIndexOf("document");
        if (docIdx >= 0 && docIdx + 1 < segs.size()) return segs.get(docIdx + 1);
        int treeIdx = segs.lastIndexOf("tree");
        if (treeIdx >= 0 && treeIdx + 1 < segs.size()) return segs.get(treeIdx + 1);
        return ROOT_DOC_ID;
    }

    private void addRow(MatrixCursor cursor, String[] cols, Node node) {
        int flags = node.isDirectory()
                ? (Document.FLAG_DIR_SUPPORTS_CREATE | Document.FLAG_SUPPORTS_DELETE)
                : (Document.FLAG_SUPPORTS_WRITE | Document.FLAG_SUPPORTS_DELETE);
        MatrixCursor.RowBuilder row = cursor.newRow();
        for (String col : cols) {
            if (Document.COLUMN_DOCUMENT_ID.equals(col)) {
                row.add(node.docId);
            } else if (Document.COLUMN_DISPLAY_NAME.equals(col)) {
                row.add(node.name);
            } else if (Document.COLUMN_MIME_TYPE.equals(col)) {
                row.add(node.mimeType);
            } else if (Document.COLUMN_SIZE.equals(col)) {
                row.add((long) node.data.length);
            } else if (Document.COLUMN_LAST_MODIFIED.equals(col)) {
                row.add(node.lastModified);
            } else if (Document.COLUMN_FLAGS.equals(col)) {
                row.add(flags);
            } else {
                row.add(null);
            }
        }
    }
}
