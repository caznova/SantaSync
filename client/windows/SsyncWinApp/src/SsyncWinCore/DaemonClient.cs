using System.Buffers;
using System.Collections.Concurrent;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace SsyncWinCore;

/// Multiplexes NDJSON requests by id and fans out events. Thread-safe.
public sealed class DaemonClient : IAsyncDisposable
{
    private readonly IDaemonTransport _transport;
    private readonly SynchronizationContext? _eventContext;
    private readonly ConcurrentDictionary<ulong, TaskCompletionSource<JsonElement>> _pending = new();
    /// Replies whose result carries the session key: decoded from raw bytes, never through JsonElement strings.
    private readonly ConcurrentDictionary<ulong, TaskCompletionSource<byte[]>> _secretPending = new();
    private long _nextId, _generation;

    /// Bumped by Fence/Lock: replies to requests sent under an older generation are discarded, never applied.
    public long Generation => Interlocked.Read(ref _generation);

    public event Action<DaemonEvent>? EventReceived;
    public event Action<string>? TransportTerminated;

    public DaemonClient(IDaemonTransport transport, SynchronizationContext? eventContext = null)
    {
        _transport = transport;
        _eventContext = eventContext;
        _transport.LineReceived += OnLine;
        _transport.Terminated += reason =>
        {
            FailAll(new DaemonException(DaemonErrorCodes.Transport, reason));
            if (_eventContext == null) TransportTerminated?.Invoke(reason);
            else _eventContext.Post(_ => TransportTerminated?.Invoke(reason), null);
        };
    }

    public Task StartAsync(CancellationToken ct = default) => _transport.StartAsync(ct);

    private void OnLine(ReadOnlyMemory<byte> line)
    {
        // Only lines carrying a key reply take the secret path (cheap marker scan); the key is decoded from
        // raw bytes and an unwaited reply is zeroed and dropped, never delivered or materialized as a string.
        if (line.Span.IndexOf("\"session_key_b64\""u8) >= 0 && NdjsonCodec.TryDecodeSecretResponse(line, out var sid, out var secret))
        {
            if (_secretPending.TryRemove(sid, out var stcs)) stcs.TrySetResult(secret);
            else CryptographicOperations.ZeroMemory(secret); // late or unsolicited key reply: discard
            return;
        }
        IncomingMessage msg;
        try { msg = NdjsonCodec.DecodeLine(line); }
        catch (NdjsonFormatException) { return; }
        switch (msg)
        {
            case IncomingMessage.Event e:
                if (_eventContext == null) EventReceived?.Invoke(e.Value);
                else
                {
                    var generation = Generation;
                    _eventContext.Post(_ => { if (generation == Generation) EventReceived?.Invoke(e.Value); }, null);
                }
                break;
            case IncomingMessage.Response r when _pending.TryRemove(r.Id, out var tcs):
                if (r.Error != null) tcs.TrySetException(r.Error);
                else tcs.TrySetResult(r.Result!.Value);
                break;
            case IncomingMessage.Response r when _secretPending.TryRemove(r.Id, out var secTcs):
                if (r.Error != null) secTcs.TrySetException(r.Error);
                else secTcs.TrySetException(new DaemonException(DaemonErrorCodes.Protocol, "missing session key"));
                break;
        }
    }

    private void FailAll(Exception e)
    {
        foreach (var id in _pending.Keys)
            if (_pending.TryRemove(id, out var tcs)) tcs.TrySetException(e);
        foreach (var id in _secretPending.Keys)
            if (_secretPending.TryRemove(id, out var stcs)) stcs.TrySetException(e);
    }

    /// Starts a new generation and fails every in-flight request with `locked`, so late replies cannot reach the UI.
    public void Fence()
    {
        Interlocked.Increment(ref _generation);
        FailAll(new DaemonException(DaemonErrorCodes.Locked, "locked"));
    }

    public async Task<JsonElement> SendAsync(DaemonRequest request, CancellationToken ct = default)
    {
        var gen = Generation;
        var id = (ulong)Interlocked.Increment(ref _nextId);
        var tcs = new TaskCompletionSource<JsonElement>(TaskCreationOptions.RunContinuationsAsynchronously);
        _pending[id] = tcs;
        using var reg = ct.Register(() => { if (_pending.TryRemove(id, out var t)) t.TrySetCanceled(ct); });
        try { await SendEncodedAsync(id, request, ct); }
        catch { _pending.TryRemove(id, out _); throw; }
        var result = await tcs.Task;
        if (gen != Generation) throw new DaemonException(DaemonErrorCodes.Locked, "locked");
        return result;
    }

    private async Task SendEncodedAsync(ulong id, DaemonRequest request, CancellationToken ct)
    {
        var buf = NdjsonCodec.EncodeRequest(id, request);
        try { await _transport.SendLineAsync(buf.WrittenMemory, ct); }
        finally { Wipe(buf); }
    }

    /// Deterministically zeroes the encoded line (it may carry key material) and resets the buffer.
    private static void Wipe(ArrayBufferWriter<byte> buf)
    {
        if (MemoryMarshal.TryGetArray<byte>(buf.WrittenMemory, out var seg) && seg.Array != null)
            CryptographicOperations.ZeroMemory(seg.Array.AsSpan(seg.Offset, seg.Count));
        buf.Clear();
    }

    public async Task<T> CallAsync<T>(string method, JsonObject? p = null, CancellationToken ct = default)
    {
        var el = await SendAsync(new DaemonRequest(method, p), ct);
        return el.Deserialize<T>(NdjsonCodec.Json) ?? throw new DaemonException(DaemonErrorCodes.Protocol, "empty result");
    }

    public Task<JsonElement> RawAsync(string method, JsonObject? p = null, CancellationToken ct = default) => SendAsync(new DaemonRequest(method, p), ct);

    private static JsonArray Arr(IEnumerable<string> xs) => new(xs.Select(x => (JsonNode)JsonValue.Create(x)).ToArray());
    private static JsonObject Snap(GcPendingSnapshot s) => new()
    {
        ["scope"] = s.Scope, ["generation"] = s.Generation, ["manifest"] = s.Manifest, ["request_id"] = s.RequestId, ["head"] = s.Head,
    };
    private static JsonObject Auth(string? currentPassword, string? recoveryKey) =>
        currentPassword != null ? new JsonObject { ["current_password"] = currentPassword } : new JsonObject { ["recovery_key"] = recoveryKey ?? "" };

    // Lifecycle
    public Task<DaemonStatus> StatusAsync() => CallAsync<DaemonStatus>("status");
    public Task<ProbeResult> ProbeServerAsync(string url, string token) => CallAsync<ProbeResult>("probe_server", new() { ["url"] = url, ["token"] = token });
    public Task<InitVaultResult> InitVaultAsync(string url, string token, string device, string password) =>
        CallAsync<InitVaultResult>("init_vault", new() { ["url"] = url, ["token"] = token, ["device_name"] = device, ["password"] = password });
    public Task<JsonElement> ConfigureAndJoinAsync(string url, string token, string device, string password, bool trustCheckpoint) =>
        RawAsync("configure_and_join", new() { ["url"] = url, ["token"] = token, ["device_name"] = device, ["password"] = password, ["trust_checkpoint"] = trustCheckpoint });
    public Task<JsonElement> JoinWithPairingUriAsync(string uri, string device) =>
        RawAsync("join_with_pairing_uri", new() { ["pairing_uri"] = uri, ["device_name"] = device });
    public Task<DevicePairing> CreateDevicePairingAsync(string? nameHint = null, string role = "rw", uint ttlSeconds = 300) =>
        CallAsync<DevicePairing>("create_device_pairing", new() { ["name_hint"] = nameHint, ["role"] = role, ["ttl_seconds"] = ttlSeconds });
    public Task<DeviceList> ListDevicesAsync() => CallAsync<DeviceList>("list_devices");
    public Task<JsonElement> RevokeDeviceAsync(string id) => RawAsync("revoke_device", new() { ["device_id"] = id });
    public Task<SyncFolderList> ListSyncFoldersAsync() => CallAsync<SyncFolderList>("list_sync_folders");
    public Task<JsonElement> UpsertSyncFolderAsync(SyncFolder folder) => RawAsync("upsert_sync_folder", new()
    {
        ["id"] = folder.Id, ["local_path"] = folder.LocalPath, ["remote_path"] = folder.RemotePath,
        ["interval_secs"] = folder.IntervalSecs, ["enabled"] = folder.Enabled, ["two_way"] = true,
    });
    public Task<JsonElement> SetSyncFolderEnabledAsync(string id, bool enabled) =>
        RawAsync("set_sync_folder_enabled", new() { ["id"] = id, ["enabled"] = enabled });
    public Task<JsonElement> RemoveSyncFolderAsync(string id) => RawAsync("remove_sync_folder", new() { ["id"] = id });
    public Task<JsonElement> RunSyncFolderAsync(string id) => RawAsync("run_sync_folder", new() { ["id"] = id });
    private static JsonObject UnlockParams(string key, string value, string mountPath, bool autoMount, MountMode mode) =>
        new() { [key] = value, ["mount_path"] = mountPath, ["auto_mount"] = autoMount, ["mount_mode"] = WireNames.Of(mode) };
    public Task<JsonElement> UnlockPasswordAsync(string password, string mountPath, bool autoMount, MountMode mode) => RawAsync("unlock_password", UnlockParams("password", password, mountPath, autoMount, mode));
    public Task<JsonElement> UnlockRecoveryKeyAsync(string key, string mountPath, bool autoMount, MountMode mode) => RawAsync("unlock_recovery_key", UnlockParams("recovery_key", key, mountPath, autoMount, mode));

    /// Sends the raw session key bytes base64-encoded inside the request; no .NET string holds key material.
    public async Task<JsonElement> UnlockSessionKeyAsync(byte[] key, string mountPath, bool autoMount, MountMode mode)
    {
        var gen = Generation;
        var id = (ulong)Interlocked.Increment(ref _nextId);
        var tcs = new TaskCompletionSource<JsonElement>(TaskCreationOptions.RunContinuationsAsynchronously);
        _pending[id] = tcs;
        var buf = NdjsonCodec.EncodeSessionKeyRequest(id, key, mountPath, autoMount, WireNames.Of(mode));
        try { await _transport.SendLineAsync(buf.WrittenMemory); }
        catch { _pending.TryRemove(id, out _); throw; }
        finally { Wipe(buf); }
        var result = await tcs.Task;
        if (gen != Generation) throw new DaemonException(DaemonErrorCodes.Locked, "locked");
        return result;
    }

    /// Returns the raw 32-byte session key the caller must zero; it never passes through strings.
    public async Task<byte[]> ExportSessionKeyAsync()
    {
        var gen = Generation;
        var id = (ulong)Interlocked.Increment(ref _nextId);
        var tcs = new TaskCompletionSource<byte[]>(TaskCreationOptions.RunContinuationsAsynchronously);
        _secretPending[id] = tcs;
        try { await SendEncodedAsync(id, new DaemonRequest("export_session_key"), CancellationToken.None); }
        catch { _secretPending.TryRemove(id, out _); throw; }
        var key = await tcs.Task;
        if (gen != Generation)
        {
            CryptographicOperations.ZeroMemory(key);
            throw new DaemonException(DaemonErrorCodes.Locked, "locked");
        }
        return key;
    }
    public Task<JsonElement> MountAsync(string mountPath, MountMode mode) => RawAsync("mount", new() { ["mount_path"] = mountPath, ["mount_mode"] = WireNames.Of(mode) });
    public Task<JsonElement> MountCloudFilesAsync(string syncRootPath) => MountAsync(syncRootPath, MountMode.CloudFiles);
    public Task<JsonElement> UnmountAsync() => RawAsync("unmount");
    public Task<JsonElement> SyncNowAsync() => RawAsync("sync_now");
    public Task<JsonElement> ImportFolderAsync(string localPath, string remoteDir, bool thumbnails, uint jobs) =>
        RawAsync("import_folder", new() { ["local_path"] = localPath, ["remote_dir"] = remoteDir, ["thumbnails"] = thumbnails, ["jobs"] = jobs });
    public Task<JsonElement> FlushUploadsAsync() => RawAsync("flush_uploads");
    public Task<StorageStats> StorageStatsAsync() => CallAsync<StorageStats>("storage_stats");
    public Task<JsonElement> ClearCacheAsync() => RawAsync("clear_cache");
    public Task<JsonElement> LockAsync() { Fence(); return RawAsync("lock"); }
    public Task<JsonElement> ResetAsync() => RawAsync("reset");
    public Task<JsonElement> ShutdownAsync() => RawAsync("shutdown");

    // Browse & in-memory streaming
    public Task<NodePage> ListChildrenAsync(string parentId, SortKey sort, bool descending, uint offset, uint limit) =>
        CallAsync<NodePage>("list_children", new() { ["parent_id"] = parentId, ["sort"] = WireNames.Of(sort), ["descending"] = descending, ["offset"] = offset, ["limit"] = limit });
    public Task<VaultNode> GetNodeAsync(string id) => CallAsync<VaultNode>("get_node", new() { ["id"] = id });
    public Task<NodeList> AncestorsAsync(string id) => CallAsync<NodeList>("ancestors", new() { ["id"] = id });
    public Task<NodePage> SearchAsync(string query, uint offset, uint limit) => CallAsync<NodePage>("search", new() { ["query"] = query, ["offset"] = offset, ["limit"] = limit });
    public Task<ThumbnailResult> ThumbnailAsync(string id) => CallAsync<ThumbnailResult>("thumbnail", new() { ["id"] = id });
    public Task<FilePreviewResult> ReadFilePreviewAsync(string id, uint maxBytes) => CallAsync<FilePreviewResult>("read_file_preview", new() { ["id"] = id, ["max_bytes"] = maxBytes });
    public Task<FileRangeResult> ReadFileRangeAsync(string id, ulong offset, uint length, CancellationToken ct = default) =>
        CallAsync<FileRangeResult>("read_file_range", new() { ["id"] = id, ["offset"] = offset, ["length"] = length }, ct);
    public Task<JsonElement> ExportFileAsync(string id, string destPath) => RawAsync("export_file", new() { ["id"] = id, ["dest_path"] = destPath });
    public Task<JsonElement> ExportNodesAsync(IEnumerable<string> ids, string destDir, string? jobId)
    {
        var p = new JsonObject { ["ids"] = Arr(ids), ["dest_dir"] = destDir };
        if (jobId != null) p["job_id"] = jobId;
        return RawAsync("export_nodes", p);
    }
    public Task<JsonElement> CancelExportAsync(string? jobId) => RawAsync("cancel_export", jobId == null ? null : new() { ["job_id"] = jobId });

    // Pins & cache
    public Task<JsonElement> SetPinnedAsync(string id, bool pinned) => RawAsync("set_pinned", new() { ["id"] = id, ["pinned"] = pinned });
    public Task<PinPage> ListPinsAsync(uint offset, uint limit) => CallAsync<PinPage>("list_pins", new() { ["offset"] = offset, ["limit"] = limit });
    public Task<PinProgress> PinDownloadStepAsync(ulong maxBytes) => CallAsync<PinProgress>("pin_download_step", new() { ["max_bytes"] = maxBytes });
    public Task<JsonElement> SetSpaceReserveAsync(ulong bytes) => RawAsync("set_space_reserve", new() { ["bytes"] = bytes });
    public Task<EvictCacheResult> EvictCacheAsync(ulong bytesToFree) => CallAsync<EvictCacheResult>("evict_cache", new() { ["bytes_to_free"] = bytesToFree });
    public Task<JsonElement> UpdateConnectionAsync(string url, string token, string device) => RawAsync("update_connection", new() { ["url"] = url, ["token"] = token, ["device_name"] = device });

    // Explorer
    public Task<UploadConflictCheckResult> CheckUploadConflictsAsync(IEnumerable<string> localPaths, string? parentId, string? remoteDir, bool sync = false)
    {
        var p = new JsonObject { ["local_paths"] = Arr(localPaths), ["sync"] = sync };
        if (parentId != null) p["parent_id"] = parentId;
        if (remoteDir != null) p["remote_dir"] = remoteDir;
        return CallAsync<UploadConflictCheckResult>("check_upload_conflicts", p);
    }
    public Task<UploadFileResult> UploadFileAsync(string localPath, string? parentId, string? remoteDir, string? relativePath, ConflictPolicy policy, bool thumbnails, string jobId)
    {
        var p = new JsonObject { ["local_path"] = localPath, ["conflict_policy"] = WireNames.Of(policy), ["thumbnails"] = thumbnails, ["job_id"] = jobId };
        if (parentId != null) p["parent_id"] = parentId;
        if (remoteDir != null) p["remote_dir"] = remoteDir;
        if (relativePath != null) p["relative_path"] = relativePath;
        return CallAsync<UploadFileResult>("upload_file", p);
    }
    public Task<JsonElement> CancelUploadAsync(string? jobId) => RawAsync("cancel_upload", jobId == null ? null : new() { ["job_id"] = jobId });
    public Task<VaultNode> CreateFolderAsync(string parentId, string name) => CallAsync<VaultNode>("create_folder", new() { ["parent_id"] = parentId, ["name"] = name });
    public Task<VaultNode> RenameNodeAsync(string id, string newName) => CallAsync<VaultNode>("rename_node", new() { ["id"] = id, ["new_name"] = newName });
    public Task<JsonElement> DeleteNodesAsync(IEnumerable<string> ids) => RawAsync("delete_nodes", new() { ["ids"] = Arr(ids) });
    public Task<JsonElement> MoveNodesAsync(IEnumerable<string> ids, string targetParentId) => RawAsync("move_nodes", new() { ["ids"] = Arr(ids), ["target_parent_id"] = targetParentId });

    // Trash & Version History
    public Task<VersionHistoryLimitResult> VersionHistoryLimitAsync() => CallAsync<VersionHistoryLimitResult>("version_history_limit");
    public Task<VersionHistoryLimitResult> SetVersionHistoryLimitAsync(uint maxVersions) => CallAsync<VersionHistoryLimitResult>("set_version_history_limit", new() { ["max_versions"] = maxVersions });
    public Task<TrashNodesResult> TrashNodesAsync(IEnumerable<string> ids) => CallAsync<TrashNodesResult>("trash_nodes", new() { ["ids"] = Arr(ids) });
    public Task<TrashPage> ListTrashAsync(uint offset, uint limit) => CallAsync<TrashPage>("list_trash", new() { ["offset"] = offset, ["limit"] = limit });
    public Task<RestoreTrashNodesResult> RestoreTrashNodesAsync(IEnumerable<string> ids) => CallAsync<RestoreTrashNodesResult>("restore_trash_nodes", new() { ["ids"] = Arr(ids) });
    public Task<PurgeTrashNodesResult> PurgeTrashNodesAsync(IEnumerable<string> ids) => CallAsync<PurgeTrashNodesResult>("purge_trash_nodes", new() { ["ids"] = Arr(ids) });
    public Task<EmptyTrashResult> EmptyTrashAsync() => CallAsync<EmptyTrashResult>("empty_trash");
    public Task<NodeVersionList> ListNodeVersionsAsync(string id) => CallAsync<NodeVersionList>("list_node_versions", new() { ["id"] = id });
    public Task<DeletedNodePage> ListDeletedNodesAsync(string? parentId, string? query, uint offset, uint limit)
    {
        var p = new JsonObject { ["offset"] = offset, ["limit"] = limit };
        if (!string.IsNullOrEmpty(parentId)) p["parent_id"] = parentId;
        if (!string.IsNullOrWhiteSpace(query)) p["query"] = query;
        return CallAsync<DeletedNodePage>("list_deleted_nodes", p);
    }
    public Task<VaultNode> RestoreNodeVersionAsync(string id, ulong versionSeq) => CallAsync<VaultNode>("restore_node_version", new() { ["id"] = id, ["version_seq"] = versionSeq });
    public Task<FilePreviewResult> ReadNodeVersionPreviewAsync(string id, ulong versionSeq, uint maxBytes) => CallAsync<FilePreviewResult>("read_node_version_preview", new() { ["id"] = id, ["version_seq"] = versionSeq, ["max_bytes"] = maxBytes });
    public Task<JsonElement> ExportNodeVersionAsync(string id, ulong versionSeq, string destPath) => RawAsync("export_node_version", new() { ["id"] = id, ["version_seq"] = versionSeq, ["dest_path"] = destPath });

    // Durable queue & transfer policy
    public Task<DurableTransferJob> TransferEnqueueAsync(string localPath, string parentId, string name, string? mime, ConflictPolicy policy)
    {
        var p = new JsonObject { ["local_path"] = localPath, ["parent_id"] = parentId, ["name"] = name, ["conflict_policy"] = WireNames.Of(policy) };
        if (mime != null) p["mime"] = mime;
        return CallAsync<DurableTransferJob>("transfer_enqueue", p);
    }
    public Task<DurableTransferList> TransferListAsync(uint offset, uint limit) => CallAsync<DurableTransferList>("transfer_list", new() { ["offset"] = offset, ["limit"] = limit });
    public Task<JsonElement> TransferRunQueueAsync(uint maxJobs) => RawAsync("transfer_run_queue", new() { ["max_jobs"] = maxJobs });
    public Task<JsonElement> TransferCancelAsync(ulong jobId) => RawAsync("transfer_cancel", new() { ["job_id"] = jobId });
    public Task<JsonElement> TransferResumeAsync(ulong jobId) => RawAsync("transfer_resume", new() { ["job_id"] = jobId });
    public Task<JsonElement> TransferRemoveAsync(ulong jobId) => RawAsync("transfer_remove", new() { ["job_id"] = jobId });
    public Task<JsonElement> SetActiveFolderAsync(string? folderId) => RawAsync("set_active_folder", folderId == null ? null : new() { ["folder_id"] = folderId });
    public Task<JsonElement> ActiveFolderAsync() => RawAsync("active_folder");
    public Task<JsonElement> SetTransferPolicyAsync(bool paused, bool wifiLanOnly, IEnumerable<TransferWindow> windows) =>
        RawAsync("set_transfer_policy", new()
        {
            ["paused"] = paused, ["wifi_lan_only"] = wifiLanOnly,
            ["windows"] = new JsonArray(windows.Select(w => (JsonNode)new JsonObject { ["start_minute"] = w.StartMinute, ["end_minute"] = w.EndMinute }).ToArray()),
        });
    public Task<JsonElement> SetNetworkClassAsync(string network) => RawAsync("set_network_class", new() { ["network"] = network });
    public Task<JsonElement> TransferPolicyBlockAsync() => RawAsync("transfer_policy_block");
    public Task<JsonElement> SetTransferLimitsAsync(ulong maxUploadBps, ulong maxDownloadBps) => RawAsync("set_transfer_limits", new() { ["max_upload_bps"] = maxUploadBps, ["max_download_bps"] = maxDownloadBps });

    // Security
    public Task<JsonElement> ChangePasswordAsync(string? currentPassword, string? recoveryKey, string newPassword)
    {
        var p = Auth(currentPassword, recoveryKey);
        p["new_password"] = newPassword;
        return RawAsync("change_password", p);
    }
    public Task<RecoveryKeyResult> RotateRecoveryKeyAsync(string? currentPassword, string? recoveryKey) => CallAsync<RecoveryKeyResult>("rotate_recovery_key", Auth(currentPassword, recoveryKey));

    // Server maintenance
    public Task<JsonElement> ServerStatsAsync() => RawAsync("server_stats");
    public Task<JsonElement> StorageFeaturesAsync() => RawAsync("storage_features");
    public Task<JsonElement> CheckpointTrustAsync() => RawAsync("checkpoint_trust");
    public Task<JsonElement> SetCheckpointTrustAsync(bool allow) => RawAsync("set_checkpoint_trust", new() { ["allow"] = allow });
    public Task<JsonElement> PublishCheckpointAsync() => RawAsync("publish_checkpoint");
    public Task<JsonElement> GcLivePreviewAsync() => RawAsync("gc_live_preview");
    public Task<JsonElement> GcCapabilitiesAsync() => RawAsync("gc_capabilities");
    public Task<JsonElement> GcDeclareFreshAsync() => RawAsync("gc_declare_fresh");
    public Task<GcDeclarePendingResult> GcDeclarePendingAsync() => CallAsync<GcDeclarePendingResult>("gc_declare_pending");
    public Task<JsonElement> GcDeclareRetryAsync(GcPendingSnapshot s) => RawAsync("gc_declare_retry", Snap(s));
    public Task<JsonElement> GcDeclareForgetAsync(GcPendingSnapshot s) => RawAsync("gc_declare_forget", Snap(s));
    public Task<JsonElement> GcDeclareDiscardExactAsync(GcPendingSnapshot s) => RawAsync("gc_declare_discard_exact", Snap(s));
    public Task<JsonElement> GcInspectMismatchAsync() => RawAsync("gc_declare_inspect_mismatch_v1");
    public Task<JsonElement> GcRecoverMismatchAsync(GcMismatchedRecord r) => RawAsync("gc_declare_recover_mismatch_v1", new()
    {
        ["scope"] = r.Scope, ["generation"] = r.Generation, ["manifest"] = r.Manifest, ["request_id"] = r.RequestId, ["head"] = r.Head,
        ["fingerprint"] = r.Fingerprint, ["recorded_vault_etag"] = r.RecordedVaultEtag, ["current_vault_etag"] = r.CurrentVaultEtag, ["confirmation"] = r.Confirmation,
    });
    public Task<JsonElement> ManagedSweepPendingAsync() => RawAsync("managed_sweep_pending");
    public Task<JsonElement> ManagedSweepPreviewAsync() => RawAsync("managed_sweep_preview");
    public Task<JsonElement> ManagedSweepConfirmAsync(string manifest) => RawAsync("managed_sweep_confirm", new() { ["manifest"] = manifest });
    public Task<JsonElement> ManagedSweepCancelAsync(string manifest) => RawAsync("managed_sweep_cancel", new() { ["manifest"] = manifest });

    public async ValueTask DisposeAsync()
    {
        FailAll(new DaemonException(DaemonErrorCodes.Transport, "client disposed"));
        await _transport.DisposeAsync();
    }
}
