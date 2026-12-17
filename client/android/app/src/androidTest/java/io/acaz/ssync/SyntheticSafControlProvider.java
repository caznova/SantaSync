package io.acaz.ssync;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;

/**
 * Unprivileged test-control provider in the same process as SyntheticDisposableSafProvider.
 * SyntheticDisposableSafProvider must be protected by MANAGE_DOCUMENTS as a DocumentsProvider,
 * so tests use this control channel for ssync:* fault injection and state inspection.
 */
public class SyntheticSafControlProvider extends ContentProvider {
    public static final String AUTHORITY = "io.acaz.ssync.test.saf.control";

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public Bundle call(String method, String arg, Bundle extras) {
        return SyntheticDisposableSafProvider.handleControlCall(method, arg, extras);
    }

    @Override
    public Cursor query(Uri uri, String[] projection, String selection, String[] selectionArgs, String sortOrder) {
        return null;
    }

    @Override
    public String getType(Uri uri) {
        return null;
    }

    @Override
    public Uri insert(Uri uri, ContentValues values) {
        return null;
    }

    @Override
    public int delete(Uri uri, String selection, String[] selectionArgs) {
        return 0;
    }

    @Override
    public int update(Uri uri, ContentValues values, String selection, String[] selectionArgs) {
        return 0;
    }
}
