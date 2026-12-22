using System.Text.Json;

namespace SsyncWinCore;

public enum MountMode { Drive, Folder, CloudFiles }
public enum ConflictPolicy { Skip, Overwrite, KeepBoth }
public enum SortKey { Name, Mtime, Size, TakenAt }

public static class WireNames
{
    public static string Of(MountMode m) => m switch
    {
        MountMode.Drive => "drive",
        MountMode.CloudFiles => "cfapi",
        _ => "folder",
    };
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
    public long? LastSyncAtMs { get; init; }
    public ulong PendingUploads { get; init; }
    public bool Syncing { get; init; }
    public StorageStats? Storage { get; init; }
    public ulong? FreeBytes { get; init; }
    public ulong? SpaceReserveBytes { get; init; }
    public ulong? PinCount { get; init; }
    public ulong? TrashCount { get; init; }
    public string? MountMode { get; init; }
    public bool ReadOnly { get; init; }
}

public sealed record DevicePairing(string Uri, string PairingId, string PairingCode, long ExpiresAtMs, string Role, int Width, bool[] Modules)
{
    public override string ToString() => "DevicePairing(<redacted>)";
}

public sealed record RegisteredDevice(string DeviceId, string Name, string Role, ulong? CreatedAtMs,
    ulong? LastSyncAtMs, bool IsCurrent, bool Revocable)
{
    public string DisplayName => IsCurrent ? $"{Name} (This PC)" : Name;
    public string LastSyncTime => SyncTime.Format(LastSyncAtMs is <= long.MaxValue ? (long?)LastSyncAtMs : null);
    public bool CanRevoke => Revocable && !IsCurrent;
}

public sealed record DeviceList(List<RegisteredDevice> Devices);

public sealed record SyncFolder(string Id, string LocalPath, string RemotePath, bool TwoWay = true,
    ulong IntervalSecs = 10, bool Enabled = true, long? LastSyncAtMs = null, string? LastStatus = null, string? LastError = null)
{
    public string Pair => $"{LocalPath} ↔ {RemotePath}";
    public string LastSyncTime => SyncTime.Format(LastSyncAtMs);
    public string ToggleLabel => Enabled ? "Disable" : "Enable";
}

public sealed record SyncFolderList(List<SyncFolder> Folders);

public sealed record ServerQuota(ulong? QuotaBytes = null, ulong? UsedBytes = null)
{
    public bool IsAvailable => QuotaBytes.HasValue;
    public bool UsageUnknown => !UsedBytes.HasValue;
    public string? Summary => QuotaBytes is { } quota
        ? $"{(UsedBytes is { } used ? VaultBrowserViewModel.FormatBytes(used) : "Unknown")} of {VaultBrowserViewModel.FormatBytes(quota)} used"
        : null;
    public double Fraction => (QuotaBytes, UsedBytes) switch
    {
        (> 0, { } used) => Math.Min(1, (double)used / QuotaBytes.Value),
        (0, > 0) => 1,
        _ => 0,
    };
}

internal static class SyncTime
{
    internal static string Format(long? ms) => ms is >= 0 and <= 253402300799999
        ? DateTimeOffset.FromUnixTimeMilliseconds(ms.Value).ToLocalTime().ToString("g") : "Never";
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
    public string TypeGlyph => IsDir ? "\uE8B7" : IsImage ? "\uEB9F" : IsVideo ? "\uE714" : IsAudio ? "\uE8D6" : IsPdf ? "\uEA90" : IsArchive ? "\uF012" : IsText ? "\uE943" : "\uE8A5";
    public string Title => string.IsNullOrEmpty(DisplayName) ? Name : DisplayName!;
    public string Extension => Path.GetExtension(Title).TrimStart('.').ToLowerInvariant();
    public bool IsImage => Mime?.StartsWith("image/") == true || Extension is "jpg" or "jpeg" or "png" or "gif" or "bmp" or "webp" or "heic" or "heif" or "avif" or "tif" or "tiff" or "ico" or "dng";
    public bool IsVideo => Mime?.StartsWith("video/") == true || Extension is "mp4" or "mov" or "m4v" or "mkv" or "avi" or "wmv" or "webm";
    public bool IsAudio => Mime?.StartsWith("audio/") == true || Extension is "mp3" or "m4a" or "aac" or "wav" or "flac" or "wma" or "ogg" or "opus";
    public bool IsPdf => Mime == "application/pdf" || Extension == "pdf";
    public bool IsArchive => Mime is "application/zip" or "application/x-tar" or "application/gzip" || Extension is "zip" or "rar" or "7z" or "tar" or "gz" or "tgz";
    public bool IsText => Mime?.StartsWith("text/") == true || Extension is "txt" or "md" or "json" or "csv" or "log" or "xml" or "yaml" or "yml" or "cs" or "rs" or "swift" or "kt" or "py" or "js" or "ts" or "html" or "css" or "ini" or "toml";

    public string KindLabel => IsDir ? "Folder"
        : IsImage ? "Image"
        : IsVideo ? "Video"
        : IsAudio ? "Audio"
        : IsPdf ? "PDF"
        : IsArchive ? "Archive"
        : IsText ? (Extension.Length > 0 ? Extension.ToUpperInvariant() + " Text" : "Text")
        : Extension.Length > 0 ? Extension.ToUpperInvariant() + " File" : "File";

    public string FormattedSize => IsDir ? "—" : VaultBrowserViewModel.FormatBytes(Size);
    public string ModifiedDisplay => TrashItem.FormatTimestamp(MtimeMs);
    public string SubtitleSummary => IsDir ? $"Folder · {ModifiedDisplay}" : $"{FormattedSize} · {KindLabel}";

    public string CategoryAccentHex => IsDir ? "#D97706"
        : IsImage ? "#7C3AED"
        : IsVideo ? "#DB2777"
        : IsAudio ? "#0891B2"
        : IsPdf ? "#DC2626"
        : IsArchive ? "#EA580C"
        : IsText ? "#2563EB"
        : "#475569";

    public string CategoryTintHex => IsDir ? "#22F59E0B"
        : IsImage ? "#228B5CF6"
        : IsVideo ? "#22EC4899"
        : IsAudio ? "#2206B6D4"
        : IsPdf ? "#22EF4444"
        : IsArchive ? "#22F97316"
        : IsText ? "#223B82F6"
        : "#2264748B";

    public bool IsPinned => !string.IsNullOrEmpty(Pin) && Pin != "none" && Pin != "false";
    public bool IsLocalAvailable => !string.IsNullOrEmpty(Local) && Local != "none" && Local != "false" && Local != "remote";
    public string PinBadge => IsPinned ? "Pinned" : "";
    public string LocalBadge => Local switch
    {
        "pinned" or "full" or "local" or "cached" => "Available Offline",
        "partial" => "Partial",
        _ when !string.IsNullOrEmpty(Local) && Local != "none" && Local != "remote" => Local!,
        _ => "",
    };
}

public sealed record NodePage(List<VaultNode> Items, ulong Total);
public sealed record NodeList(List<VaultNode> Items);
public sealed record ThumbnailResult(string? DataB64);
public sealed record FilePreviewResult(string DataB64 = "", ulong Size = 0, string Mime = "", bool Truncated = false);
public sealed record FileRangeResult(string DataB64 = "", ulong Offset = 0, ulong Size = 0, string Mime = "", bool Eof = false);
public sealed record PinInfo(VaultNode Node, ulong FileCount = 0, ulong TotalBytes = 0, ulong LocalFileCount = 0, ulong LocalBytes = 0)
{
    public string FormattedTotalBytes => VaultBrowserViewModel.FormatBytes(TotalBytes);
    public string FormattedLocalBytes => VaultBrowserViewModel.FormatBytes(LocalBytes);
    public string SyncRatioDisplay => Node.IsDir ? $"{LocalFileCount} / {FileCount} files" : (LocalFileCount > 0 || LocalBytes >= TotalBytes && TotalBytes > 0 ? "Ready offline" : "Pending download");
    public double ProgressFraction => TotalBytes > 0 ? Math.Clamp((double)LocalBytes / TotalBytes, 0.0, 1.0) : (LocalFileCount >= FileCount && FileCount > 0 ? 1.0 : 0.0);
}
public sealed record PinPage(List<PinInfo> Items, ulong Total);
public sealed record PinProgress(ulong DownloadedBytes = 0, ulong? StoredBytes = null, ulong RemainingBytes = 0, ulong RemainingFiles = 0, ulong FailedFiles = 0, bool Done = false);
public sealed record EvictCacheResult(ulong FreedBytes = 0);
public sealed record UploadConflictItem(string LocalPath = "", string? RelativePath = null, ulong LocalSize = 0, string? ConflictKind = null, bool LikelyIdentical = false, VaultNode? Existing = null);
public sealed record UploadConflictCheckResult(string? ParentId = null, ulong TotalFiles = 0, ulong TotalBytes = 0, List<UploadConflictItem>? Items = null, List<UploadConflictItem>? Conflicts = null);
public sealed record UploadFileResult(string JobId = "", string Status = "", VaultNode? Node = null, ulong HeadSeq = 0);
public sealed record UploadProgress(string JobId = "", string Phase = "", ulong FilesDone = 0, ulong FilesTotal = 0, ulong BytesDone = 0, ulong BytesTotal = 0, ulong BytesPerSecond = 0);
public sealed record MountChanged(bool Mounted = false, string? MountPath = null, string? MountMode = null);
public sealed record DurableTransferJob(ulong Id = 0, string State = "", string ParentId = "", string Name = "", ulong Size = 0, ulong BytesDone = 0, string? NodeId = null, string? Error = null)
{
    public string FormattedSize => VaultBrowserViewModel.FormatBytes(Size);
    public string FormattedDone => VaultBrowserViewModel.FormatBytes(BytesDone);
    public string ProgressSummary => Size > 0 ? $"{FormattedDone} / {FormattedSize}" : FormattedDone;
    public double ProgressFraction => Size > 0 ? Math.Clamp((double)BytesDone / Size, 0.0, 1.0) : (State == "done" ? 1.0 : 0.0);
    public string StateBadge => State.Length == 0 ? "Queued" : char.ToUpperInvariant(State[0]) + State[1..];
}
public sealed record DurableTransferList(List<DurableTransferJob> Jobs);
public sealed record DurableTransferProgress(ulong Id = 0, ulong BytesDone = 0, ulong BytesTotal = 0);
public sealed record TransferWindow(ushort StartMinute, ushort EndMinute)
{
    public bool IsValid => StartMinute < 1440 && EndMinute <= 1440 && StartMinute != EndMinute;
}
public sealed record GcPendingSnapshot(string Scope, string Generation, string Manifest, string RequestId, ulong Head);
public sealed record GcDeclarePendingResult(GcPendingSnapshot? Pending);
public sealed record GcMismatchedRecord(string Scope, string Generation, string Manifest, string RequestId, ulong Head, string Fingerprint, string RecordedVaultEtag, string CurrentVaultEtag, string Confirmation);

public sealed record VersionHistoryLimitResult(uint MaxVersions = 5);
public sealed record TrashNodesResult(ulong TrashedCount = 0, ulong HeadSeq = 0);
public sealed record RestoreTrashNodesResult(List<VaultNode> Items, ulong HeadSeq = 0);
public sealed record PurgeTrashNodesResult(ulong PurgedCount = 0, ulong HeadSeq = 0);
public sealed record EmptyTrashResult(ulong EmptiedCount = 0, ulong HeadSeq = 0);

public sealed record TrashItem(VaultNode Node, string OriginalParentId = "", string OriginalParentPath = "/", ulong TrashedSeq = 0, long TrashedAtMs = 0)
{
    public string Title => Node.Title;
    public string FormattedSize => Node.FormattedSize;
    public string KindLabel => Node.KindLabel;
    public string TrashedAtDisplay => FormatTimestamp(TrashedAtMs);
    internal static string FormatTimestamp(long ms) =>
        ms is > 0 and <= 253402300799999 ? DateTimeOffset.FromUnixTimeMilliseconds(ms).LocalDateTime.ToString("g") : "—";
}

public sealed record TrashPage(List<TrashItem> Items, ulong Total);

public sealed record VaultNodeVersion(
    string NodeId = "",
    ulong VersionSeq = 0,
    ulong SourceSeq = 0,
    string SourceOp = "",
    string Name = "",
    string ParentId = "",
    string ParentPath = "/",
    string Kind = "file",
    ulong Size = 0,
    long MtimeMs = 0,
    long CreatedAtMs = 0,
    string DeviceName = "",
    string? ContentHashHex = null,
    bool HasThumb = false,
    bool IsCurrentHead = false,
    string Lifecycle = "live")
{
    public bool IsDir => Kind == "dir";
    public string FormattedSize => IsDir ? "—" : VaultBrowserViewModel.FormatBytes(Size);
    public string StatusBadge => IsCurrentHead ? "Current (Head)" : Lifecycle == "trashed" ? "In Trash" : Lifecycle == "purged" ? "Deleted" : $"v{VersionSeq}";
    public string TimestampDisplay => TrashItem.FormatTimestamp(CreatedAtMs > 0 ? CreatedAtMs : MtimeMs);
}

public sealed record NodeVersionList(List<VaultNodeVersion> Items, uint MaxVersions = 5);

public sealed record DeletedVaultNode(
    string Id = "",
    string Name = "",
    string Kind = "file",
    ulong Size = 0,
    long MtimeMs = 0,
    ulong DeletedSeq = 0,
    long DeletedAtMs = 0,
    string DeviceName = "",
    string OriginalParentId = "",
    string OriginalParentPath = "/",
    uint VersionCount = 0)
{
    public bool IsDir => Kind == "dir";
    public string TypeGlyph => IsDir ? "\uE8B7" : "\uE8A5";
    public string KindLabel => IsDir ? "Folder" : "File";
    public string FormattedSize => IsDir ? "—" : VaultBrowserViewModel.FormatBytes(Size);
    public string DeletedAtDisplay => TrashItem.FormatTimestamp(DeletedAtMs > 0 ? DeletedAtMs : MtimeMs);
}

public sealed record DeletedNodePage(List<DeletedVaultNode> Items, ulong Total);
