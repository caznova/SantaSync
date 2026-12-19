using System.Text.Json;

namespace SsyncWinCore;

public enum MountMode { Drive, Folder }
public enum ConflictPolicy { Skip, Overwrite, KeepBoth }
public enum SortKey { Name, Mtime, Size, TakenAt }

public static class WireNames
{
    public static string Of(MountMode m) => m == MountMode.Drive ? "drive" : "folder";
    public static string Of(ConflictPolicy p) => p switch { ConflictPolicy.Skip => "skip", ConflictPolicy.Overwrite => "overwrite", _ => "keep_both" };
    public static string Of(SortKey s) => s switch { SortKey.Name => "name", SortKey.Mtime => "mtime", SortKey.Size => "size", _ => "taken_at" };
}

public sealed record StorageStats(ulong PinnedBytes = 0, ulong CacheBytes = 0, ulong ThumbBytes = 0, ulong IndexBytes = 0);

public sealed record DaemonStatus
{
    public string VaultState { get; init; } = "not_configured";
    public bool Mounted { get; init; }
    public string? MountPath { get; init; }
    public string? ServerUrl { get; init; }
    public string? DeviceName { get; init; }
    public ulong HeadSeq { get; init; }
    public ulong PendingUploads { get; init; }
    public bool Syncing { get; init; }
    public StorageStats? Storage { get; init; }
    public ulong? FreeBytes { get; init; }
    public ulong? SpaceReserveBytes { get; init; }
    public ulong? PinCount { get; init; }
    public string? MountMode { get; init; }
    public bool ReadOnly { get; init; }
}

public sealed record ProbeResult(string? ServerVersion = null, bool VaultInitialized = false);

public sealed record InitVaultResult(string RecoveryKey = "", string? VaultId = null, bool Unconfirmed = false)
{
    public override string ToString() => "InitVaultResult(<redacted>)";
}

public sealed record RecoveryKeyResult(string RecoveryKey = "", bool Unconfirmed = false)
{
    public override string ToString() => "RecoveryKeyResult(<redacted>)";
}

public sealed record VaultNode
{
    public const string RootId = "00000000000000000000000000000000";
    public string Id { get; init; } = "";
    public string? ParentId { get; init; }
    public string Name { get; init; } = "";
    public string? DisplayName { get; init; }
    public string Kind { get; init; } = "file";
    public ulong Size { get; init; }
    public long MtimeMs { get; init; }
    public string? Mime { get; init; }
    public uint? Width { get; init; }
    public uint? Height { get; init; }
    public ulong? DurationMs { get; init; }
    public long? TakenAtMs { get; init; }
    public bool HasThumb { get; init; }
    public string? Pin { get; init; }
    public string? Local { get; init; }

    public bool IsDir => Kind == "dir";
    public string DayGroup
    {
        get
        {
            if (IsDir) return "Folders";
            var ms = TakenAtMs is > 0 and <= 253402300799999 ? TakenAtMs.Value : MtimeMs;
            if (ms is <= 0 or > 253402300799999) return "Unknown date";
            return DateTimeOffset.FromUnixTimeMilliseconds(ms).LocalDateTime.ToString("D");
        }
    }
    public string TypeGlyph => IsDir ? "\uE8B7" : IsImage ? "\uEB9F" : IsVideo ? "\uE714" : IsAudio ? "\uE8D6" : "\uE8A5";
    public string Title => string.IsNullOrEmpty(DisplayName) ? Name : DisplayName!;
    public string Extension => Path.GetExtension(Title).TrimStart('.').ToLowerInvariant();
    public bool IsImage => Mime?.StartsWith("image/") == true || Extension is "jpg" or "jpeg" or "png" or "gif" or "bmp" or "webp" or "heic" or "tif" or "tiff";
    public bool IsVideo => Mime?.StartsWith("video/") == true || Extension is "mp4" or "mov" or "m4v" or "mkv" or "avi" or "wmv";
    public bool IsAudio => Mime?.StartsWith("audio/") == true || Extension is "mp3" or "m4a" or "aac" or "wav" or "flac" or "wma";
    public bool IsPdf => Mime == "application/pdf" || Extension == "pdf";
    public bool IsText => Mime?.StartsWith("text/") == true || Extension is "txt" or "md" or "json" or "csv" or "log" or "xml" or "yaml" or "yml" or "cs" or "rs" or "swift" or "kt" or "py" or "js" or "ts" or "html" or "css" or "ini" or "toml";
}

public sealed record NodePage(List<VaultNode> Items, ulong Total);
public sealed record NodeList(List<VaultNode> Items);
public sealed record ThumbnailResult(string? DataB64);
public sealed record FilePreviewResult(string DataB64 = "", ulong Size = 0, string Mime = "", bool Truncated = false);
public sealed record FileRangeResult(string DataB64 = "", ulong Offset = 0, ulong Size = 0, string Mime = "", bool Eof = false);
public sealed record PinInfo(VaultNode Node, ulong FileCount = 0, ulong TotalBytes = 0, ulong LocalFileCount = 0, ulong LocalBytes = 0);
public sealed record PinPage(List<PinInfo> Items, ulong Total);
public sealed record PinProgress(ulong DownloadedBytes = 0, ulong? StoredBytes = null, ulong RemainingBytes = 0, ulong RemainingFiles = 0, ulong FailedFiles = 0, bool Done = false);
public sealed record EvictCacheResult(ulong FreedBytes = 0);
public sealed record UploadConflictItem(string LocalPath = "", string? RelativePath = null, ulong LocalSize = 0, string? ConflictKind = null, bool LikelyIdentical = false, VaultNode? Existing = null);
public sealed record UploadConflictCheckResult(string? ParentId = null, ulong TotalFiles = 0, ulong TotalBytes = 0, List<UploadConflictItem>? Items = null, List<UploadConflictItem>? Conflicts = null);
public sealed record UploadFileResult(string JobId = "", string Status = "", VaultNode? Node = null, ulong HeadSeq = 0);
public sealed record UploadProgress(string JobId = "", string Phase = "", ulong FilesDone = 0, ulong FilesTotal = 0, ulong BytesDone = 0, ulong BytesTotal = 0, ulong BytesPerSecond = 0);
public sealed record MountChanged(bool Mounted = false, string? MountPath = null, string? MountMode = null);
public sealed record DurableTransferJob(ulong Id = 0, string State = "", string ParentId = "", string Name = "", ulong Size = 0, ulong BytesDone = 0, string? NodeId = null, string? Error = null);
public sealed record DurableTransferList(List<DurableTransferJob> Jobs);
public sealed record DurableTransferProgress(ulong Id = 0, ulong BytesDone = 0, ulong BytesTotal = 0);
public sealed record TransferWindow(ushort StartMinute, ushort EndMinute)
{
    public bool IsValid => StartMinute < 1440 && EndMinute <= 1440 && StartMinute != EndMinute;
}
public sealed record GcPendingSnapshot(string Scope, string Generation, string Manifest, string RequestId, ulong Head);
public sealed record GcDeclarePendingResult(GcPendingSnapshot? Pending);
public sealed record GcMismatchedRecord(string Scope, string Generation, string Manifest, string RequestId, ulong Head, string Fingerprint, string RecordedVaultEtag, string CurrentVaultEtag, string Confirmation);
