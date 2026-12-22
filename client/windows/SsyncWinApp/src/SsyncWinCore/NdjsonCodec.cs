using System.Buffers;
using System.Text.Encodings.Web;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace SsyncWinCore;

/// A daemon method plus its params. ToString() never contains secrets, names, paths or queries.
public sealed class DaemonRequest
{
    public string Method { get; }
    public JsonObject Params { get; }

    public DaemonRequest(string method, JsonObject? @params = null)
    {
        Method = method;
        Params = @params ?? new JsonObject();
    }

    public override string ToString() => $"DaemonRequest({Method})";

    public static readonly string[] AllMethods =
    {
        "status", "probe_server", "init_vault", "configure_and_join", "unlock_password", "unlock_recovery_key",
        "unlock_session_key", "export_session_key", "mount", "unmount", "sync_now", "import_folder",
        "flush_uploads", "storage_stats", "clear_cache", "lock", "reset", "shutdown",
        "list_children", "get_node", "ancestors", "search", "thumbnail", "read_file_preview", "export_file",
        "set_pinned", "list_pins", "pin_download_step", "set_space_reserve", "evict_cache", "update_connection",
        "check_upload_conflicts", "upload_file", "cancel_upload", "create_folder", "rename_node", "delete_nodes",
        "move_nodes", "change_password", "rotate_recovery_key",
        "read_file_range", "export_nodes", "cancel_export", "server_stats", "set_transfer_limits",
        "storage_features", "checkpoint_trust", "set_checkpoint_trust", "publish_checkpoint",
        "gc_live_preview", "gc_declare_fresh", "gc_declare_discard_exact", "managed_sweep_pending",
        "managed_sweep_preview", "managed_sweep_confirm", "managed_sweep_cancel",
        "transfer_enqueue", "transfer_list", "transfer_run_queue", "transfer_cancel", "transfer_resume",
        "transfer_remove", "set_active_folder", "active_folder", "set_transfer_policy", "set_network_class",
        "transfer_policy_block", "gc_declare_pending", "gc_declare_retry", "gc_declare_forget",
        "gc_capabilities", "gc_declare_inspect_mismatch_v1", "gc_declare_recover_mismatch_v1",
        "version_history_limit", "set_version_history_limit", "trash_nodes", "list_trash",
        "restore_trash_nodes", "purge_trash_nodes", "empty_trash", "list_node_versions",
        "list_deleted_nodes", "restore_node_version", "read_node_version_preview", "export_node_version",
        "create_device_pairing", "join_with_pairing_uri", "list_devices", "revoke_device",
        "list_sync_folders", "upsert_sync_folder", "remove_sync_folder", "set_sync_folder_enabled", "run_sync_folder",
    };
}

public static class DaemonErrorCodes
{
    public const string NotConfigured = "not_configured", Locked = "locked", WrongPassword = "wrong_password",
        Network = "network", Unauthorized = "unauthorized", Protocol = "protocol", NotFound = "not_found",
        InvalidArgument = "invalid_argument", Corrupt = "corrupt", NoSpace = "no_space", Io = "io",
        Cancelled = "cancelled", MountFailed = "mount_failed", AlreadyMounted = "already_mounted",
        Internal = "internal", Forbidden = "forbidden", Conflict = "conflict", PolicyBlocked = "policy_blocked",
        UploadBusy = "upload_busy", RateLimited = "rate_limited", Transport = "transport";
}

public sealed class DaemonException : Exception
{
    public const ulong MaxRetryAfterMs = 3_600_000;
    public string Code { get; }
    public ulong? RetryAfterMs { get; }

    public DaemonException(string code, string message, ulong? retryAfterMs = null) : base(message)
    {
        Code = code;
        RetryAfterMs = code is DaemonErrorCodes.UploadBusy or DaemonErrorCodes.RateLimited && retryAfterMs is { } r
            ? Math.Min(r, MaxRetryAfterMs) : null;
    }

    public override string ToString() => $"DaemonException({Code})";
}

public sealed record DaemonEvent(string Name, JsonElement Data)
{
    public static readonly string[] Known =
    {
        "state_changed", "sync_update", "upload_progress", "export_progress", "mount_changed",
        "durable_transfers_changed", "durable_transfer_progress", "error",
    };

    public T As<T>() => Data.Deserialize<T>(NdjsonCodec.Json)!;
}

public abstract record IncomingMessage
{
    public sealed record Response(ulong Id, JsonElement? Result, DaemonException? Error) : IncomingMessage;
    public sealed record Event(DaemonEvent Value) : IncomingMessage;
}

public sealed class NdjsonFormatException(string message) : Exception(message);

public static class NdjsonCodec
{
    public static readonly JsonSerializerOptions Json = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
        PropertyNameCaseInsensitive = true,
        Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
    };

    private static readonly JsonWriterOptions WriterOptions = new() { Encoder = Json.Encoder, SkipValidation = true };

    /// `{"id":N,"method":"…","params":{…}}` + newline, UTF-8 without BOM.
    public static ArrayBufferWriter<byte> EncodeRequest(ulong id, DaemonRequest request)
    {
        var buf = new ArrayBufferWriter<byte>();
        using (var w = new Utf8JsonWriter(buf, WriterOptions))
        {
            w.WriteStartObject();
            w.WriteNumber("id", id);
            w.WriteString("method", request.Method);
            w.WritePropertyName("params");
            request.Params.WriteTo(w, Json);
            w.WriteEndObject();
        }
        buf.GetSpan(1)[0] = (byte)'\n';
        buf.Advance(1);
        return buf;
    }

    /// Same shape for `unlock_session_key`, but the key is base64-written from raw bytes: no .NET string
    /// ever holds key material. The caller must clear the returned buffer after sending.
    public static ArrayBufferWriter<byte> EncodeSessionKeyRequest(ulong id, byte[] key, string mountPath, bool autoMount, string mountMode)
    {
        var buf = new ArrayBufferWriter<byte>();
        using (var w = new Utf8JsonWriter(buf, WriterOptions))
        {
            w.WriteStartObject();
            w.WriteNumber("id", id);
            w.WriteString("method", "unlock_session_key");
            w.WriteStartObject("params");
            w.WritePropertyName("session_key_b64");
            w.WriteBase64StringValue(key);
            w.WriteString("mount_path", mountPath);
            w.WriteBoolean("auto_mount", autoMount);
            w.WriteString("mount_mode", mountMode);
            w.WriteEndObject();
            w.WriteEndObject();
        }
        buf.GetSpan(1)[0] = (byte)'\n';
        buf.Advance(1);
        return buf;
    }

    /// Extracts `result.session_key_b64` straight from the line bytes as decoded key bytes; never a string.
    /// False when the line holds no such key (callers then take the generic path).
    public static bool TryDecodeSecretResponse(ReadOnlyMemory<byte> line, out ulong id, out byte[] key)
    {
        id = 0;
        key = Array.Empty<byte>();
        var reader = new Utf8JsonReader(line.Span);
        var depth = 0;
        var inResult = false;
        while (reader.Read())
        {
            switch (reader.TokenType)
            {
                case JsonTokenType.StartObject:
                case JsonTokenType.StartArray: depth++; break;
                case JsonTokenType.EndObject:
                case JsonTokenType.EndArray:
                    depth--;
                    if (depth < 2) inResult = false;
                    break;
                case JsonTokenType.PropertyName:
                    var name = reader.ValueSpan;
                    if (!reader.Read()) return false;
                    if (reader.TokenType is JsonTokenType.StartObject or JsonTokenType.StartArray)
                    {
                        if (depth == 1 && name.SequenceEqual("result"u8)) inResult = reader.TokenType == JsonTokenType.StartObject;
                        depth++;
                    }
                    else if (depth == 2 && inResult && name.SequenceEqual("session_key_b64"u8)
                        && reader.TokenType == JsonTokenType.String && reader.TryGetBytesFromBase64(out var decoded))
                        key = decoded ?? Array.Empty<byte>();
                    else if (depth == 1 && name.SequenceEqual("id"u8) && reader.TokenType == JsonTokenType.Number)
                        id = reader.GetUInt64();
                    break;
            }
        }
        return id != 0 && key.Length > 0;
    }

    public static IncomingMessage DecodeLine(ReadOnlyMemory<byte> line)
    {
        JsonDocument doc;
        try { doc = JsonDocument.Parse(line); }
        catch (JsonException) { throw new NdjsonFormatException("invalid JSON"); }
        using (doc)
        {
            var root = doc.RootElement;
            if (root.ValueKind != JsonValueKind.Object) throw new NdjsonFormatException("not a JSON object");
            if (root.TryGetProperty("event", out var ev) && ev.ValueKind == JsonValueKind.String)
            {
                var data = root.TryGetProperty("data", out var d) ? d.Clone() : JsonDocument.Parse("{}").RootElement.Clone();
                return new IncomingMessage.Event(new DaemonEvent(ev.GetString()!, data));
            }
            if (!root.TryGetProperty("id", out var idEl) || idEl.ValueKind != JsonValueKind.Number || !idEl.TryGetUInt64(out var id))
                throw new NdjsonFormatException("missing id");
            if (!root.TryGetProperty("ok", out var okEl) || okEl.ValueKind is not (JsonValueKind.True or JsonValueKind.False))
                throw new NdjsonFormatException("missing ok");
            if (okEl.GetBoolean())
            {
                var result = root.TryGetProperty("result", out var r) ? r.Clone() : JsonDocument.Parse("{}").RootElement.Clone();
                return new IncomingMessage.Response(id, result, null);
            }
            if (!root.TryGetProperty("error", out var err) || err.ValueKind != JsonValueKind.Object)
                return new IncomingMessage.Response(id, null, new DaemonException(DaemonErrorCodes.Protocol, "error reply without error"));
            var code = err.TryGetProperty("code", out var c) && c.ValueKind == JsonValueKind.String ? c.GetString()! : DaemonErrorCodes.Internal;
            var msg = err.TryGetProperty("message", out var m) && m.ValueKind == JsonValueKind.String ? m.GetString()! : "";
            ulong? retry = err.TryGetProperty("retry_after_ms", out var ra) && ra.ValueKind == JsonValueKind.Number && ra.TryGetUInt64(out var rv) ? rv : null;
            return new IncomingMessage.Response(id, null, new DaemonException(code, msg, retry));
        }
    }
}
