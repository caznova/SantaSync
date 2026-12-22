using System.Collections.ObjectModel;
using System.Diagnostics;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;

namespace SsyncWinCore;

/// Bounded LRU of decoded thumbnail bytes; every evicted / wiped buffer is zeroed.
public sealed class ThumbnailCache(int capacity = ThumbnailCache.DefaultCapacity)
{
    public const int DefaultCapacity = 600;
    private readonly Dictionary<string, LinkedListNode<(string Id, byte[] Data)>> _map = new();
    private readonly LinkedList<(string Id, byte[] Data)> _lru = new();
    public int Count => _map.Count;

    public byte[]? Get(string id)
    {
        if (!_map.TryGetValue(id, out var n)) return null;
        _lru.Remove(n);
        _lru.AddFirst(n);
        return n.Value.Data;
    }

    public void Put(string id, byte[] data)
    {
        if (_map.Remove(id, out var old)) { _lru.Remove(old); CryptographicOperations.ZeroMemory(old.Value.Data); }
        _map[id] = _lru.AddFirst((id, data));
        while (_map.Count > capacity)
        {
            var last = _lru.Last!;
            _lru.RemoveLast();
            _map.Remove(last.Value.Id);
            CryptographicOperations.ZeroMemory(last.Value.Data);
        }
    }

    public void RemoveForNode(string nodeId)
    {
        var prefix = nodeId + ":";
        foreach (var key in _map.Keys.Where(k => k == nodeId || k.StartsWith(prefix, StringComparison.Ordinal)).ToList())
        {
            if (_map.Remove(key, out var removed))
            {
                _lru.Remove(removed);
                CryptographicOperations.ZeroMemory(removed.Value.Data);
            }
        }
    }

    public void Wipe()
    {
        foreach (var (_, d) in _lru) CryptographicOperations.ZeroMemory(d);
        _lru.Clear();
        _map.Clear();
    }
}

/// Monotonic `upload_busy` Retry-After gate: a later, shorter hint never shortens an active cooldown.
public sealed class RetryAfterGate(Func<long>? clockMs = null)
{
    private readonly Func<long> _clock = clockMs ?? (() => Environment.TickCount64);
    private long _until;

    public void Block(ulong retryAfterMs)
    {
        var until = _clock() + (long)Math.Min(retryAfterMs, DaemonException.MaxRetryAfterMs);
        if (until > _until) _until = until;
    }

    public bool CanRun => _clock() >= _until;
    public int SecondsRemaining => (int)Math.Max(0, (_until - _clock() + 999) / 1000);
}

/// Up to 32 UTC minute-of-day windows for the durable transfer policy.
public sealed class DurableScheduleDraft
{
    public const int MaxWindows = 32;
    public List<TransferWindow> Windows { get; } = new();
    public bool Paused { get; set; }
    public bool WifiLanOnly { get; set; }

    public string? Add(ushort startMinute, ushort endMinute)
    {
        var w = new TransferWindow(startMinute, endMinute);
        if (!w.IsValid) return "Start and end must be different times of day.";
        if (Windows.Count >= MaxWindows) return $"At most {MaxWindows} windows.";
        if (Windows.Contains(w)) return "That window already exists.";
        Windows.Add(w);
        return null;
    }
}

/// Pins download in bounded 32 MiB steps; on `no_space` evicts cache once and retries.
public sealed class DownloadGuard(DaemonClient client)
{
    public const ulong StepBytes = 32UL << 20;
    public int EvictionCount { get; private set; }

    public async Task<PinProgress> RunAsync(Func<bool> stillValid, Action<PinProgress>? progress = null, CancellationToken ct = default)
    {
        var last = new PinProgress();
        var evictedSinceProgress = false;
        while (!ct.IsCancellationRequested && stillValid())
        {
            try
            {
                last = await client.PinDownloadStepAsync(StepBytes);
                evictedSinceProgress = false;
                progress?.Invoke(last);
                if (last.Done) break;
            }
            catch (DaemonException e) when (e.Code == DaemonErrorCodes.NoSpace && !evictedSinceProgress)
            {
                evictedSinceProgress = true;
                EvictionCount++;
                var freed = await client.EvictCacheAsync(Math.Max(StepBytes, last.RemainingBytes == 0 ? StepBytes : Math.Min(last.RemainingBytes, StepBytes * 4)));
                if (freed.FreedBytes == 0) throw;
            }
        }
        return last;
    }
}

public enum PreviewKind { None, Image, Text, Pdf, Audio, Video, Unsupported }

public sealed class PreviewContent : IDisposable
{
    public PreviewKind Kind { get; init; }
    public VaultNode? Node { get; init; }
    public byte[]? Bytes { get; init; }
    public string? Text { get; init; }
    public bool Truncated { get; init; }
    public VaultRangeStream? Stream { get; init; }

    public void Dispose()
    {
        if (Bytes != null) CryptographicOperations.ZeroMemory(Bytes);
        Stream?.Dispose();
    }
}

public enum BrowserPane { Files, Search, Pins, Trash, Transfers, Storage, Settings }

/// File-explorer state for the vault browser window.
public sealed class VaultBrowserViewModel : ObservableObject
{
    public const uint PageSize = 500;
    public const int MaxImagePreviewBytes = 32 << 20;
    public const int MaxVersionImagePreviewBytes = 8 << 20;
    public const int MaxTextPreviewBytes = 512 << 10;
    public const string ReservedTrashDirName = ".ssync-trash";
    private readonly DaemonClient _client;
    private long _generation;
    private readonly Stack<string> _back = new(), _forward = new();
    private readonly HashSet<string> _cut = new();

    public ThumbnailCache Thumbnails { get; } = new();
    public RetryAfterGate UploadGate { get; }
    public DurableScheduleDraft Schedule { get; } = new();
    public ObservableCollection<VaultNode> Items { get; } = new();
    public ObservableCollection<VaultNode> Breadcrumbs { get; } = new();
    public ObservableCollection<VaultNode> SearchResults { get; } = new();
    public ObservableCollection<PinInfo> Pins { get; } = new();
    public ObservableCollection<TrashItem> TrashItems { get; } = new();
    public ObservableCollection<DeletedVaultNode> DeletedNodes { get; } = new();
    public ObservableCollection<VaultNodeVersion> NodeVersions { get; } = new();
    public ObservableCollection<DurableTransferJob> Transfers { get; } = new();
    public ObservableCollection<RegisteredDevice> Devices { get; } = new();
    public ObservableCollection<SyncFolder> SyncFolders { get; } = new();
    public HashSet<string> SelectedIds { get; } = new();

    public VaultBrowserViewModel(DaemonClient client, Func<long>? clockMs = null)
    {
        _client = client;
        UploadGate = new RetryAfterGate(clockMs);
        _client.EventReceived += OnEvent;
    }

    private string _folderId = VaultNode.RootId, _searchQuery = "", _deletedSearchQuery = "";
    private SortKey _sort = SortKey.Name;
    private bool _descending, _gridView, _busy;
    private string? _error, _serverInfo, _gcInfo, _sweepManifest;
    private BrowserPane _pane = BrowserPane.Files;
    private PreviewContent? _preview, _versionPreview;
    private GcPendingSnapshot? _gcPending;
    private ServerQuota _serverQuota = new();
    private ulong _total, _totalSearch, _totalPins, _totalTrash, _totalDeleted;
    private uint _versionHistoryLimit = 5;

    public long Generation => Interlocked.Read(ref _generation);
    public string CurrentFolderId { get => _folderId; private set => Set(ref _folderId, value); }
    public SortKey Sort { get => _sort; set { if (Set(ref _sort, value)) _ = RefreshAsync(); } }
    public bool Descending { get => _descending; set { if (Set(ref _descending, value)) _ = RefreshAsync(); } }
    public bool IsGridView { get => _gridView; set => Set(ref _gridView, value); }
    public bool IsBusy { get => _busy; private set => Set(ref _busy, value); }
    public string? ErrorMessage { get => _error; set => Set(ref _error, value); }
    public string SearchQuery { get => _searchQuery; set => Set(ref _searchQuery, value); }
    public string DeletedSearchQuery { get => _deletedSearchQuery; set => Set(ref _deletedSearchQuery, value); }
    public BrowserPane Pane { get => _pane; set => Set(ref _pane, value); }
    public PreviewContent? Preview { get => _preview; private set { var old = _preview; if (Set(ref _preview, value)) old?.Dispose(); } }
    public PreviewContent? VersionPreview { get => _versionPreview; private set { var old = _versionPreview; if (Set(ref _versionPreview, value)) old?.Dispose(); } }
    public GcPendingSnapshot? GcPending { get => _gcPending; private set => Set(ref _gcPending, value); }
    public ServerQuota ServerQuota { get => _serverQuota; private set => Set(ref _serverQuota, value); }
    public string? ServerInfo { get => _serverInfo; private set => Set(ref _serverInfo, value); }
    public string? GcInfo { get => _gcInfo; private set => Set(ref _gcInfo, value); }
    public string? SweepManifest { get => _sweepManifest; private set => Set(ref _sweepManifest, value); }
    public ulong TotalItems { get => _total; private set { if (Set(ref _total, value)) OnPropertyChanged(nameof(HasMoreItems)); } }
    public ulong TotalSearch { get => _totalSearch; private set { if (Set(ref _totalSearch, value)) OnPropertyChanged(nameof(HasMoreSearch)); } }
    public ulong TotalPins { get => _totalPins; private set { if (Set(ref _totalPins, value)) OnPropertyChanged(nameof(HasMorePins)); } }
    public ulong TotalTrash { get => _totalTrash; private set { if (Set(ref _totalTrash, value)) OnPropertyChanged(nameof(HasMoreTrash)); } }
    public ulong TotalDeleted { get => _totalDeleted; private set { if (Set(ref _totalDeleted, value)) OnPropertyChanged(nameof(HasMoreDeleted)); } }
    public uint VersionHistoryLimit { get => _versionHistoryLimit; private set => Set(ref _versionHistoryLimit, value); }
    public bool HasMoreItems => (ulong)Items.Count < TotalItems;
    public bool HasMoreSearch => (ulong)SearchResults.Count < TotalSearch;
    public bool HasMorePins => (ulong)Pins.Count < TotalPins;
    public bool HasMoreTrash => (ulong)TrashItems.Count < TotalTrash;
    public bool HasMoreDeleted => (ulong)DeletedNodes.Count < TotalDeleted;
    public bool CanGoBack => _back.Count > 0;
    public bool CanGoForward => _forward.Count > 0;
    public bool HasCut => _cut.Count > 0;

    private void OnEvent(DaemonEvent e)
    {
        try
        {
            switch (e.Name)
            {
                case "durable_transfers_changed": ReplaceAll(Transfers, e.As<DurableTransferList>().Jobs); break;
                case "sync_update": _ = RefreshAsync(); break;
            }
        }
        catch (JsonException) { }
    }

    private static void ReplaceAll<T>(ObservableCollection<T> c, IEnumerable<T> items)
    {
        c.Clear();
        foreach (var i in items) c.Add(i);
    }

    private static void AppendUnique<T>(ObservableCollection<T> c, IEnumerable<T> items, Func<T, string> keyOf)
    {
        var seen = new HashSet<string>(c.Select(keyOf));
        foreach (var i in items)
            if (seen.Add(keyOf(i))) c.Add(i);
    }

    private void NotifyPagination()
    {
        OnPropertyChanged(nameof(HasMoreItems));
        OnPropertyChanged(nameof(HasMoreSearch));
        OnPropertyChanged(nameof(HasMorePins));
        OnPropertyChanged(nameof(HasMoreTrash));
        OnPropertyChanged(nameof(HasMoreDeleted));
    }

    private void InvalidateNodes(IEnumerable<string> ids)
    {
        var cutChanged = false;
        foreach (var id in ids)
        {
            Thumbnails.RemoveForNode(id);
            if (Preview?.Node?.Id == id) Preview = null;
            if (VersionPreview?.Node?.Id == id) VersionPreview = null;
            if (_cut.Remove(id)) cutChanged = true;
        }
        if (cutChanged) Notify();
    }

    private async Task RefreshActiveSearchIfAnyAsync()
    {
        if (SearchQuery.Trim().Length > 0 && SearchResults.Count > 0)
            await SearchAsync();
    }
    /// Runs an RPC and applies the result only if no Lock / WipeMemory happened meanwhile.
    private async Task<bool> Guarded<T>(Func<Task<T>> call, Action<T> apply)
    {
        var gen = Generation;
        IsBusy = true;
        try
        {
            var r = await call();
            if (gen != Generation)
            {
                if (r is IDisposable d) d.Dispose();
                if (r is byte[] b) CryptographicOperations.ZeroMemory(b);
                return false;
            }
            ErrorMessage = null;
            apply(r);
            return true;
        }
        catch (DaemonException e)
        {
            if (gen == Generation) ErrorMessage = VaultViewModel.UserMessage(e.Code);
            if (e.Code == DaemonErrorCodes.UploadBusy && e.RetryAfterMs is { } ms) UploadGate.Block(ms);
            return false;
        }
        finally { IsBusy = false; }
    }

    /// Synchronously drops all plaintext (thumbnails, preview, lists) and fences in-flight replies.
    public void WipeMemory()
    {
        Interlocked.Increment(ref _generation);
        ClearThumbnails();
        Preview = null;
        VersionPreview = null;
        Items.Clear();
        SearchResults.Clear();
        Breadcrumbs.Clear();
        Pins.Clear();
        TrashItems.Clear();
        DeletedNodes.Clear();
        NodeVersions.Clear();
        Devices.Clear();
        SyncFolders.Clear();
        ServerQuota = new();
        ServerInfo = null;
        SelectedIds.Clear();
        _cut.Clear();
        _back.Clear();
        _forward.Clear();
        CurrentFolderId = VaultNode.RootId;
        SearchQuery = "";
        DeletedSearchQuery = "";
        TotalItems = TotalSearch = TotalPins = TotalTrash = TotalDeleted = 0;
        Notify();
        NotifyPagination();
    }

    // Navigation
    public Task<bool> RefreshAsync() => Guarded(
        async () => (await _client.ListChildrenAsync(CurrentFolderId, Sort, Descending, 0, PageSize), await _client.AncestorsAsync(CurrentFolderId)),
        r =>
        {
            ReplaceAll(Items, r.Item1.Items);
            TotalItems = r.Item1.Total;
            ReplaceAll(Breadcrumbs, r.Item2.Items);
            if (Pane == BrowserPane.Files) SelectedIds.IntersectWith(Items.Select(i => i.Id));
            OnPropertyChanged(nameof(HasMoreItems));
        });

    public Task<bool> LoadMoreItemsAsync() => !HasMoreItems ? Task.FromResult(false) : Guarded(
        () => _client.ListChildrenAsync(CurrentFolderId, Sort, Descending, (uint)Items.Count, PageSize),
        r =>
        {
            AppendUnique(Items, r.Items, x => x.Id);
            TotalItems = Math.Max((ulong)Items.Count, r.Total);
            OnPropertyChanged(nameof(HasMoreItems));
        });

    public async Task<bool> OpenContainingFolderAsync(VaultNode node)
    {
        var parentId = string.IsNullOrEmpty(node.ParentId) ? VaultNode.RootId : node.ParentId!;
        Pane = BrowserPane.Files;
        var ok = await OpenFolderAsync(parentId);
        if (ok && Items.Any(i => i.Id == node.Id))
        {
            SelectedIds.Clear();
            SelectedIds.Add(node.Id);
            OnPropertyChanged(nameof(SelectedIds));
        }
        return ok;
    }

    public Task<bool> OpenFolderAsync(string folderId)
    {
        if (folderId != CurrentFolderId) { _back.Push(CurrentFolderId); _forward.Clear(); }
        CurrentFolderId = folderId;
        Notify();
        return RefreshAsync();
    }

    public Task<bool> GoBackAsync()
    {
        if (_back.Count == 0) return Task.FromResult(false);
        _forward.Push(CurrentFolderId);
        CurrentFolderId = _back.Pop();
        Notify();
        return RefreshAsync();
    }

    public Task<bool> GoForwardAsync()
    {
        if (_forward.Count == 0) return Task.FromResult(false);
        _back.Push(CurrentFolderId);
        CurrentFolderId = _forward.Pop();
        Notify();
        return RefreshAsync();
    }

    private void Notify()
    {
        OnPropertyChanged(nameof(CanGoBack));
        OnPropertyChanged(nameof(CanGoForward));
        OnPropertyChanged(nameof(HasCut));
    }

    public Task<bool> SearchAsync()
    {
        var q = SearchQuery.Trim();
        if (q.Length == 0) { SearchResults.Clear(); TotalSearch = 0; OnPropertyChanged(nameof(HasMoreSearch)); return Task.FromResult(true); }
        return Guarded(() => _client.SearchAsync(q, 0, PageSize), r =>
        {
            ReplaceAll(SearchResults, r.Items);
            TotalSearch = r.Total;
            if (Pane == BrowserPane.Search) SelectedIds.IntersectWith(SearchResults.Select(i => i.Id));
            OnPropertyChanged(nameof(HasMoreSearch));
        });
    }

    public Task<bool> LoadMoreSearchAsync()
    {
        var q = SearchQuery.Trim();
        if (q.Length == 0 || !HasMoreSearch) return Task.FromResult(false);
        return Guarded(() => _client.SearchAsync(q, (uint)SearchResults.Count, PageSize), r =>
        {
            AppendUnique(SearchResults, r.Items, x => x.Id);
            TotalSearch = Math.Max((ulong)SearchResults.Count, r.Total);
            OnPropertyChanged(nameof(HasMoreSearch));
        });
    }

    private long _thumbnailEpoch;
    public void ClearThumbnails()
    {
        _thumbnailEpoch++;
        Thumbnails.Wipe();
    }

    // Thumbnails & preview
    public async Task<byte[]?> GetThumbnailAsync(VaultNode node)
    {
        if (!node.HasThumb) return null;
        var key = $"{node.Id}:{node.MtimeMs}:{node.Size}";
        if (Thumbnails.Get(key) is { } hit) return hit;
        var epoch = _thumbnailEpoch;
        try
        {
            var data = (await _client.ThumbnailAsync(node.Id)).DataB64;
            if (epoch != _thumbnailEpoch || string.IsNullOrEmpty(data)) return null;
            var bytes = Convert.FromBase64String(data);
            Thumbnails.Put(key, bytes);
            return bytes;
        }
        catch (Exception ex) when (ex is DaemonException or FormatException or OperationCanceledException) { return null; }
    }

    public static PreviewKind KindOf(VaultNode n) =>
        n.IsDir ? PreviewKind.None : n.IsImage ? PreviewKind.Image : n.IsPdf ? PreviewKind.Pdf : n.IsVideo ? PreviewKind.Video
        : n.IsAudio ? PreviewKind.Audio : n.IsText ? PreviewKind.Text : PreviewKind.Unsupported;

    /// Decodes UTF-8 preview text, trimming 1–3 trailing incomplete UTF-8 continuation/lead bytes
    /// when `truncated == true` so byte-boundary truncation never emits U+FFFD replacement chars.
    public static string DecodeSafeUtf8(ReadOnlySpan<byte> bytes, bool truncated)
    {
        if (bytes.IsEmpty) return "";
        if (truncated)
        {
            var maxBack = Math.Min(3, bytes.Length);
            for (var k = 1; k <= maxBack; k++)
            {
                var b = bytes[bytes.Length - k];
                if ((b & 0x80) == 0) break; // ASCII byte: sequence complete
                if ((b & 0xC0) == 0x80) continue; // UTF-8 continuation byte: inspect lead byte
                var expected = (b & 0xE0) == 0xC0 ? 2 : (b & 0xF0) == 0xE0 ? 3 : (b & 0xF8) == 0xF0 ? 4 : 1;
                if (k < expected) bytes = bytes[..^k];
                break;
            }
        }
        return Encoding.UTF8.GetString(bytes);
    }

    public Task<bool> OpenPreviewAsync(VaultNode node)
    {
        var kind = KindOf(node);
        switch (kind)
        {
            case PreviewKind.Image when node.Size <= MaxImagePreviewBytes:
            case PreviewKind.Text:
                var max = kind == PreviewKind.Image ? MaxImagePreviewBytes : MaxTextPreviewBytes;
                return Guarded(async () => await _client.ReadFilePreviewAsync(node.Id, (uint)max), r =>
                {
                    var bytes = Convert.FromBase64String(r.DataB64);
                    if (kind == PreviewKind.Text)
                    {
                        Preview = new PreviewContent { Kind = kind, Node = node, Text = DecodeSafeUtf8(bytes, r.Truncated), Truncated = r.Truncated };
                        CryptographicOperations.ZeroMemory(bytes);
                    }
                    else Preview = new PreviewContent { Kind = kind, Node = node, Bytes = bytes, Truncated = r.Truncated };
                });
            case PreviewKind.Pdf or PreviewKind.Audio or PreviewKind.Video:
                Preview = new PreviewContent { Kind = kind, Node = node, Stream = new VaultRangeStream(_client, node.Id, (long)node.Size) };
                return Task.FromResult(true);
            default:
                Preview = new PreviewContent { Kind = PreviewKind.Unsupported, Node = node };
                return Task.FromResult(true);
        }
    }

    public void ClosePreview() => Preview = null;
    public void CloseVersionPreview() => VersionPreview = null;

    // Selection, cut / move, folders
    public void ToggleSelection(string id) { if (!SelectedIds.Remove(id)) SelectedIds.Add(id); OnPropertyChanged(nameof(SelectedIds)); }
    public void SelectAll() { SelectedIds.UnionWith(Items.Select(i => i.Id)); OnPropertyChanged(nameof(SelectedIds)); }
    public void ClearSelection() { SelectedIds.Clear(); OnPropertyChanged(nameof(SelectedIds)); }

    public void CutSelection()
    {
        _cut.Clear();
        _cut.UnionWith(SelectedIds);
        Notify();
    }

    public async Task<bool> PasteAsync(string? targetFolderId = null)
    {
        var target = targetFolderId ?? CurrentFolderId;
        if (_cut.Count == 0 || _cut.Contains(target)) return false;
        var ids = _cut.ToArray();
        var ok = await Guarded(() => _client.MoveNodesAsync(ids, target), _ => { _cut.Clear(); SelectedIds.Clear(); });
        Notify();
        if (ok) { await RefreshAsync(); await RefreshActiveSearchIfAnyAsync(); }
        return ok;
    }

    public static string? ValidateName(string? name, IEnumerable<string>? siblings = null, bool isRoot = false)
    {
        var n = name?.Trim() ?? "";
        if (n.Length == 0) return "Enter a name.";
        if (n is "." or ".." || (isRoot && string.Equals(n, ReservedTrashDirName, StringComparison.OrdinalIgnoreCase))) return "That name is reserved.";
        if (Encoding.UTF8.GetByteCount(n) > 255) return "The name is too long.";
        if (n.IndexOfAny(new[] { '/', '\\' }) >= 0 || n.Any(char.IsControl)) return "Names can't contain slashes or control characters.";
        if (siblings?.Any(s => string.Equals(s, n, StringComparison.OrdinalIgnoreCase)) == true) return "An item with that name already exists.";
        return null;
    }

    public async Task<bool> CreateFolderAsync(string name)
    {
        if (ValidateName(name, Items.Select(i => i.Title), CurrentFolderId == VaultNode.RootId) is { } err) { ErrorMessage = err; return false; }
        return await Guarded(() => _client.CreateFolderAsync(CurrentFolderId, name.Trim()), _ => { }) && await RefreshAsync();
    }

    public async Task<bool> RenameAsync(VaultNode node, string newName)
    {
        var isRoot = (string.IsNullOrEmpty(node.ParentId) ? CurrentFolderId : node.ParentId) == VaultNode.RootId;
        if (ValidateName(newName, Items.Where(i => i.Id != node.Id).Select(i => i.Title), isRoot) is { } err) { ErrorMessage = err; return false; }
        if (!await Guarded(() => _client.RenameNodeAsync(node.Id, newName.Trim()), _ => InvalidateNodes(new[] { node.Id }))) return false;
        await RefreshAsync();
        await RefreshActiveSearchIfAnyAsync();
        return true;
    }

    public async Task<bool> TrashSelectionAsync()
    {
        if (SelectedIds.Count == 0) return false;
        return await TrashNodesAsync(SelectedIds.ToArray());
    }

    public async Task<bool> TrashNodesAsync(IReadOnlyCollection<string> ids)
    {
        if (ids.Count == 0) return false;
        var arr = ids.ToArray();
        var ok = await Guarded(() => _client.TrashNodesAsync(arr), _ =>
        {
            foreach (var id in arr) SelectedIds.Remove(id);
            InvalidateNodes(arr);
        });
        if (!ok) return false;
        await RefreshAsync();
        await RefreshActiveSearchIfAnyAsync();
        return true;
    }

    public async Task<bool> DeleteSelectionAsync()
    {
        if (SelectedIds.Count == 0) return false;
        var ids = SelectedIds.ToArray();
        var ok = await Guarded(() => _client.DeleteNodesAsync(ids), _ =>
        {
            SelectedIds.Clear();
            InvalidateNodes(ids);
        });
        if (!ok) return false;
        await RefreshAsync();
        await RefreshActiveSearchIfAnyAsync();
        return true;
    }

    public Task<bool> ExportSelectionAsync(string destDir) =>
        Guarded(() => _client.ExportNodesAsync(SelectedIds.ToArray(), destDir, Guid.NewGuid().ToString("N")), _ => { });

    /// Exports a single file or historical version via an exclusive sibling temp file and atomic replace,
    /// so user-confirmed SaveFileDialog overwrites work cleanly without clobbering on mid-stream errors.
    private async Task<bool> ExportViaTempAsync(string destPath, Func<string, Task> writeTemp)
    {
        var fullDest = Path.GetFullPath(destPath);
        var dir = Path.GetDirectoryName(fullDest);
        if (string.IsNullOrEmpty(dir) || !Directory.Exists(dir))
        {
            ErrorMessage = "Choose a valid destination folder.";
            return false;
        }
        var tempPath = Path.Combine(dir, $".ssync-export-{Guid.NewGuid():N}.tmp");
        return await Guarded(async () =>
        {
            try
            {
                if (File.Exists(fullDest))
                {
                    var fi = new FileInfo(fullDest);
                    if (fi.LinkTarget != null || (fi.Attributes & FileAttributes.ReparsePoint) != 0)
                        throw new DaemonException(DaemonErrorCodes.InvalidArgument, "reparse point");
                }
                await writeTemp(tempPath);
                if (File.Exists(fullDest))
                {
                    var fi = new FileInfo(fullDest);
                    if (fi.LinkTarget != null || (fi.Attributes & FileAttributes.ReparsePoint) != 0)
                        throw new DaemonException(DaemonErrorCodes.InvalidArgument, "reparse point");
                }
                File.Move(tempPath, fullDest, overwrite: true);
                return true;
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                throw new DaemonException(DaemonErrorCodes.Io, "export write failed");
            }
            finally
            {
                try { if (File.Exists(tempPath)) File.Delete(tempPath); } catch { }
            }
        }, _ => { });
    }

    public Task<bool> ExportSingleFileAsync(string nodeId, string destPath) =>
        ExportViaTempAsync(destPath, tmp => _client.ExportFileAsync(nodeId, tmp));

    // Trash & Version History
    public Task<bool> RefreshTrashAsync() => Guarded(
        async () => (await _client.ListTrashAsync(0, PageSize), await _client.ListDeletedNodesAsync(null, DeletedSearchQuery, 0, PageSize)),
        r =>
        {
            ReplaceAll(TrashItems, r.Item1.Items);
            TotalTrash = r.Item1.Total;
            ReplaceAll(DeletedNodes, r.Item2.Items);
            TotalDeleted = r.Item2.Total;
            OnPropertyChanged(nameof(HasMoreTrash));
            OnPropertyChanged(nameof(HasMoreDeleted));
        });

    public Task<bool> LoadMoreTrashAsync() => !HasMoreTrash ? Task.FromResult(false) : Guarded(
        () => _client.ListTrashAsync((uint)TrashItems.Count, PageSize),
        r =>
        {
            AppendUnique(TrashItems, r.Items, x => x.Node.Id);
            TotalTrash = Math.Max((ulong)TrashItems.Count, r.Total);
            OnPropertyChanged(nameof(HasMoreTrash));
        });

    public Task<bool> SearchDeletedNodesAsync() => Guarded(
        () => _client.ListDeletedNodesAsync(null, DeletedSearchQuery, 0, PageSize),
        r =>
        {
            ReplaceAll(DeletedNodes, r.Items);
            TotalDeleted = r.Total;
            OnPropertyChanged(nameof(HasMoreDeleted));
        });

    public Task<bool> LoadMoreDeletedAsync() => !HasMoreDeleted ? Task.FromResult(false) : Guarded(
        () => _client.ListDeletedNodesAsync(null, DeletedSearchQuery, (uint)DeletedNodes.Count, PageSize),
        r =>
        {
            AppendUnique(DeletedNodes, r.Items, x => x.Id);
            TotalDeleted = Math.Max((ulong)DeletedNodes.Count, r.Total);
            OnPropertyChanged(nameof(HasMoreDeleted));
        });

    public async Task<bool> RestoreTrashAsync(IReadOnlyCollection<string> ids)
    {
        if (ids.Count == 0) return false;
        if (!await Guarded(() => _client.RestoreTrashNodesAsync(ids), _ => { })) return false;
        await RefreshTrashAsync();
        await RefreshAsync();
        await RefreshActiveSearchIfAnyAsync();
        return true;
    }

    public async Task<bool> PurgeTrashAsync(IReadOnlyCollection<string> ids)
    {
        if (ids.Count == 0) return false;
        var arr = ids.ToArray();
        if (!await Guarded(() => _client.PurgeTrashNodesAsync(arr), _ => InvalidateNodes(arr))) return false;
        await RefreshTrashAsync();
        return true;
    }

    public async Task<bool> EmptyTrashAsync()
    {
        var ids = TrashItems.Select(t => t.Node.Id).ToArray();
        if (!await Guarded(() => _client.EmptyTrashAsync(), _ => InvalidateNodes(ids))) return false;
        await RefreshTrashAsync();
        return true;
    }

    public Task<bool> LoadNodeVersionsAsync(string nodeId) => Guarded(
        () => _client.ListNodeVersionsAsync(nodeId),
        r =>
        {
            ReplaceAll(NodeVersions, r.Items);
            VersionHistoryLimit = r.MaxVersions;
        });

    public Task<bool> OpenVersionPreviewAsync(string nodeId, string fileName, VaultNodeVersion version)
    {
        if (version.IsDir)
        {
            VersionPreview = new PreviewContent { Kind = PreviewKind.Unsupported, Node = new VaultNode { Id = nodeId, Name = fileName, Kind = "dir" } };
            return Task.FromResult(true);
        }
        var synthetic = new VaultNode { Id = nodeId, Name = string.IsNullOrEmpty(version.Name) ? fileName : version.Name, Kind = "file", Size = version.Size, MtimeMs = version.MtimeMs };
        var kind = synthetic.IsImage && version.Size <= MaxVersionImagePreviewBytes
            ? PreviewKind.Image
            : synthetic.IsText
                ? PreviewKind.Text
                : PreviewKind.Unsupported;
        if (kind == PreviewKind.Unsupported)
        {
            VersionPreview = new PreviewContent { Kind = PreviewKind.Unsupported, Node = synthetic };
            return Task.FromResult(true);
        }
        var max = kind == PreviewKind.Image ? MaxVersionImagePreviewBytes : MaxTextPreviewBytes;
        return Guarded(() => _client.ReadNodeVersionPreviewAsync(nodeId, version.VersionSeq, (uint)max), r =>
        {
            var bytes = Convert.FromBase64String(r.DataB64);
            if (kind == PreviewKind.Text)
            {
                VersionPreview = new PreviewContent { Kind = kind, Node = synthetic, Text = DecodeSafeUtf8(bytes, r.Truncated), Truncated = r.Truncated };
                CryptographicOperations.ZeroMemory(bytes);
            }
            else VersionPreview = new PreviewContent { Kind = kind, Node = synthetic, Bytes = bytes, Truncated = r.Truncated };
        });
    }

    public Task<bool> ExportNodeVersionAsync(string nodeId, ulong versionSeq, string destPath) =>
        ExportViaTempAsync(destPath, tmp => _client.ExportNodeVersionAsync(nodeId, versionSeq, tmp));

    public async Task<bool> RestoreNodeVersionAsync(string nodeId, ulong versionSeq)
    {
        if (!await Guarded(() => _client.RestoreNodeVersionAsync(nodeId, versionSeq), _ => InvalidateNodes(new[] { nodeId }))) return false;
        await LoadNodeVersionsAsync(nodeId);
        await RefreshAsync();
        if (Pane == BrowserPane.Trash || TrashItems.Count > 0 || DeletedNodes.Count > 0) await RefreshTrashAsync();
        await RefreshActiveSearchIfAnyAsync();
        return true;
    }

    // Uploads with conflict resolution. The resolver returns null to cancel.
    public async Task<int> UploadAsync(IReadOnlyList<string> localPaths, Func<UploadConflictCheckResult, Task<ConflictPolicy?>> resolve)
    {
        if (!UploadGate.CanRun) { ErrorMessage = $"Server busy. Retry in {UploadGate.SecondsRemaining}s."; return 0; }
        UploadConflictCheckResult? check = null;
        if (!await Guarded(() => _client.CheckUploadConflictsAsync(localPaths, CurrentFolderId, null), r => check = r) || check == null) return 0;
        var policy = ConflictPolicy.KeepBoth;
        var conflicted = new HashSet<string>((check.Conflicts ?? new()).Select(c => c.LocalPath));
        if (conflicted.Count > 0)
        {
            if (await resolve(check) is not { } chosen) return 0;
            policy = chosen;
        }
        var items = check.Items is { Count: > 0 } ? check.Items : localPaths.Select(p => new UploadConflictItem(p)).ToList();
        var uploaded = 0;
        foreach (var item in items)
        {
            if (policy == ConflictPolicy.Skip && conflicted.Contains(item.LocalPath)) continue;
            var ok = await Guarded(() => _client.UploadFileAsync(item.LocalPath, CurrentFolderId, null, item.RelativePath,
                conflicted.Contains(item.LocalPath) ? policy : ConflictPolicy.KeepBoth, true, Guid.NewGuid().ToString("N")), _ => { });
            if (ok) uploaded++;
            else if (!UploadGate.CanRun) break;
        }
        await RefreshAsync();
        return uploaded;
    }

    // Offline pins
    public Task<bool> RefreshPinsAsync() => Guarded(() => _client.ListPinsAsync(0, PageSize), r =>
    {
        ReplaceAll(Pins, r.Items);
        TotalPins = r.Total;
        OnPropertyChanged(nameof(HasMorePins));
    });

    public Task<bool> LoadMorePinsAsync() => !HasMorePins ? Task.FromResult(false) : Guarded(
        () => _client.ListPinsAsync((uint)Pins.Count, PageSize),
        r =>
        {
            AppendUnique(Pins, r.Items, x => x.Node.Id);
            TotalPins = Math.Max((ulong)Pins.Count, r.Total);
            OnPropertyChanged(nameof(HasMorePins));
        });

    public async Task<bool> SetPinnedAsync(VaultNode node, bool pinned)
    {
        if (!await Guarded(() => _client.SetPinnedAsync(node.Id, pinned), _ => { })) return false;
        if (pinned) await DownloadPinsAsync();
        return await RefreshPinsAsync();
    }

    public async Task<PinProgress?> DownloadPinsAsync()
    {
        var gen = Generation;
        try { return await new DownloadGuard(_client).RunAsync(() => gen == Generation); }
        catch (DaemonException e) { if (gen == Generation) ErrorMessage = VaultViewModel.UserMessage(e.Code); return null; }
    }

    // Durable queue
    public Task<bool> RefreshTransfersAsync() => Guarded(() => _client.TransferListAsync(0, PageSize), r => ReplaceAll(Transfers, r.Jobs));

    public async Task<bool> EnqueueAsync(string localPath, ConflictPolicy policy = ConflictPolicy.KeepBoth) =>
        await Guarded(() => _client.TransferEnqueueAsync(localPath, CurrentFolderId, Path.GetFileName(localPath), null, policy), _ => { }) && await RefreshTransfersAsync();

    public async Task<bool> RunQueueAsync()
    {
        if (!UploadGate.CanRun) { ErrorMessage = $"Server busy. Retry in {UploadGate.SecondsRemaining}s."; return false; }
        return await Guarded(() => _client.TransferRunQueueAsync(4), _ => { }) && await RefreshTransfersAsync();
    }

    public async Task<bool> CancelTransferAsync(ulong id) => await Guarded(() => _client.TransferCancelAsync(id), _ => { }) && await RefreshTransfersAsync();
    public async Task<bool> ResumeTransferAsync(ulong id) => await Guarded(() => _client.TransferResumeAsync(id), _ => { }) && await RefreshTransfersAsync();
    public async Task<bool> RemoveTransferAsync(ulong id) => await Guarded(() => _client.TransferRemoveAsync(id), _ => { }) && await RefreshTransfersAsync();
    public Task<bool> ApplyScheduleAsync() => Guarded(() => _client.SetTransferPolicyAsync(Schedule.Paused, Schedule.WifiLanOnly, Schedule.Windows.ToArray()), _ => { });
    public Task<bool> SetTransferLimitsAsync(ulong up, ulong down) => Guarded(() => _client.SetTransferLimitsAsync(up, down), _ => { });

    // Storage, server, checkpoint, GC, managed sweep
    public Task<bool> RefreshDevicesAsync() => Guarded(_client.ListDevicesAsync, r => ReplaceAll(Devices, r.Devices));

    public async Task<DevicePairing?> CreateDevicePairingAsync(string role)
    {
        DevicePairing? pairing = null;
        await Guarded(() => _client.CreateDevicePairingAsync(role: role), r => pairing = r);
        return pairing;
    }

    public async Task<bool> RevokeDeviceAsync(RegisteredDevice device) => device.CanRevoke
        && await Guarded(() => _client.RevokeDeviceAsync(device.DeviceId), _ => { }) && await RefreshDevicesAsync();

    public Task<bool> RefreshSyncFoldersAsync() => Guarded(_client.ListSyncFoldersAsync, r => ReplaceAll(SyncFolders, r.Folders));
    public async Task<bool> AddSyncFolderAsync(string localPath, string remotePath, ulong intervalSecs = 10) =>
        await Guarded(() => _client.UpsertSyncFolderAsync(new(Guid.NewGuid().ToString("N"), localPath, remotePath, IntervalSecs: intervalSecs)), _ => { })
        && await RefreshSyncFoldersAsync();
    public async Task<bool> ToggleSyncFolderAsync(SyncFolder folder) =>
        await Guarded(() => _client.SetSyncFolderEnabledAsync(folder.Id, !folder.Enabled), _ => { }) && await RefreshSyncFoldersAsync();
    public async Task<bool> RemoveSyncFolderAsync(SyncFolder folder) =>
        await Guarded(() => _client.RemoveSyncFolderAsync(folder.Id), _ => { }) && await RefreshSyncFoldersAsync();

    public async Task<bool> RunSyncFolderAsync(SyncFolder folder)
    {
        var generation = Generation;
        var ok = await Guarded(() => _client.RunSyncFolderAsync(folder.Id), _ => { });
        if (generation != Generation) return false;
        var error = ErrorMessage;
        var refreshed = await RefreshSyncFoldersAsync();
        if (generation == Generation && !ok) ErrorMessage = error;
        return ok && refreshed;
    }

    public Task<bool> RefreshQuotaAsync() => Guarded(_client.ServerStatsAsync, ApplyQuota);
    private void ApplyQuota(JsonElement stats) => ServerQuota = stats.Deserialize<ServerQuota>(NdjsonCodec.Json) ?? new();

    private static string Pretty(JsonElement e) => JsonSerializer.Serialize(e, new JsonSerializerOptions { WriteIndented = true });

    public Task<bool> RefreshServerAsync() => Guarded(
        async () => (await _client.ServerStatsAsync(), await _client.StorageFeaturesAsync(), await _client.CheckpointTrustAsync()),
        r =>
        {
            ApplyQuota(r.Item1);
            ServerInfo = $"{Pretty(r.Item1)}\n{Pretty(r.Item2)}\n{Pretty(r.Item3)}";
        });

    public Task<bool> SetCheckpointTrustAsync(bool allow) => Guarded(() => _client.SetCheckpointTrustAsync(allow), _ => { });
    public Task<bool> PublishCheckpointAsync() => Guarded(() => _client.PublishCheckpointAsync(), r => GcInfo = Pretty(r));
    public Task<bool> GcPreviewAsync() => Guarded(() => _client.GcLivePreviewAsync(), r => GcInfo = Pretty(r));
    public async Task<bool> GcDeclareFreshAsync() => await Guarded(() => _client.GcDeclareFreshAsync(), r => GcInfo = Pretty(r)) && await RefreshGcPendingAsync();
    public Task<bool> RefreshGcPendingAsync() => Guarded(() => _client.GcDeclarePendingAsync(), r => GcPending = r.Pending);

    /// Acts only on the exact displayed snapshot; if the helper's pending declaration changed meanwhile, refuses.
    public async Task<bool> GcActOnPendingAsync(GcPendingSnapshot shown, string action)
    {
        GcDeclarePendingResult? current = null;
        if (!await Guarded(() => _client.GcDeclarePendingAsync(), r => current = r)) return false;
        if (current?.Pending != shown)
        {
            GcPending = current?.Pending;
            ErrorMessage = "The pending cleanup changed. Review it again.";
            return false;
        }
        Func<Task<JsonElement>> call = action switch
        {
            "retry" => () => _client.GcDeclareRetryAsync(shown),
            "forget" => () => _client.GcDeclareForgetAsync(shown),
            "discard" => () => _client.GcDeclareDiscardExactAsync(shown),
            _ => throw new ArgumentOutOfRangeException(nameof(action)),
        };
        return await Guarded(call, r => GcInfo = Pretty(r)) && await RefreshGcPendingAsync();
    }

    public Task<bool> SweepPreviewAsync() => Guarded(() => _client.ManagedSweepPreviewAsync(), r =>
    {
        GcInfo = Pretty(r);
        SweepManifest = r.TryGetProperty("manifest", out var m) && m.ValueKind == JsonValueKind.String ? m.GetString() : null;
    });

    public async Task<bool> SweepConfirmAsync()
    {
        if (SweepManifest is not { } m) return false;
        return await Guarded(() => _client.ManagedSweepConfirmAsync(m), r => { GcInfo = Pretty(r); SweepManifest = null; });
    }

    public async Task<bool> SweepCancelAsync()
    {
        if (SweepManifest is not { } m) return false;
        return await Guarded(() => _client.ManagedSweepCancelAsync(m), r => { GcInfo = Pretty(r); SweepManifest = null; });
    }

    public Task<bool> EvictCacheAsync(ulong bytes) => Guarded(() => _client.EvictCacheAsync(bytes), _ => { });
    public Task<bool> ClearCacheAsync() => Guarded(() => _client.ClearCacheAsync(), _ => { });

    public static string FormatBytes(ulong b)
    {
        string[] u = { "B", "KB", "MB", "GB", "TB" };
        double v = b;
        var i = 0;
        while (v >= 1024 && i < u.Length - 1) { v /= 1024; i++; }
        return i == 0 ? $"{b} B" : $"{v:0.#} {u[i]}";
    }

    internal static long NowMs() => Stopwatch.GetTimestamp() * 1000 / Stopwatch.Frequency;
}
