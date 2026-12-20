using System.Text;
using System.Text.Json.Nodes;
using SsyncWinCore;

namespace SsyncWinCore.Tests;

public class WindowsBugfixRegressionTests
{
    [Fact]
    public async Task PendingRecoveryKeyClearsOnLockStateChangeAndTransportExit()
    {
        var (t, c) = H.Make();
        var current = "not_configured";
        t.Handler = (m, _) => m switch
        {
            "status" => new DaemonStatus { VaultState = current },
            "init_vault" => (current = "unlocked") is var _ ? new InitVaultResult(new string('R', 52)) : null,
            "rotate_recovery_key" => new RecoveryKeyResult(new string('K', 52)),
            "lock" => (current = "locked") is var _ ? new JsonObject() : null,
            _ => new JsonObject(),
        };
        var vm = new VaultViewModel(c, H.Prefs());
        vm.ServerUrl = "https://h";
        vm.Token = "tok";
        vm.Password = "password1";
        vm.ConfirmPassword = "password1";
        Assert.True(await vm.CreateVaultAsync());
        Assert.Equal(AppScreen.RecoveryKey, vm.Screen);
        Assert.NotNull(vm.PendingRecoveryKey);

        // LockAsync must immediately clear PendingRecoveryKey so locked screen never exposes the key.
        await vm.LockAsync();
        Assert.Null(vm.PendingRecoveryKey);
        Assert.False(vm.RecoveryKeyConfirmed);
        Assert.Equal(AppScreen.Locked, vm.Screen);

        // Rotate recovery key, then receive a daemon-side locked state_changed event.
        current = "unlocked";
        await vm.RefreshAsync();
        Assert.True(await vm.RotateRecoveryKeyAsync("password1", null));
        Assert.Equal(AppScreen.RecoveryKey, vm.Screen);
        t.Emit("state_changed", new DaemonStatus { VaultState = "locked" });
        Assert.Null(vm.PendingRecoveryKey);
        Assert.Equal(AppScreen.Locked, vm.Screen);

        // Transport termination also wipes any unconfirmed PendingRecoveryKey.
        current = "unlocked";
        await vm.RefreshAsync();
        Assert.True(await vm.RotateRecoveryKeyAsync("password1", null));
        Assert.NotNull(vm.PendingRecoveryKey);
        t.Kill();
        Assert.Null(vm.PendingRecoveryKey);
    }

    [Fact]
    public void ZeroingLineBufferZeroesOnResizeDispatchAndDispose()
    {
        var buf = new ZeroingLineBuffer(64);
        var firstBacking = buf.DebugBackingBuffer;
        var dispatched = new List<string>();

        // Feed partial secret larger than 64 bytes to force resize.
        var part1 = Encoding.UTF8.GetBytes(new string('S', 90));
        buf.Feed(part1, _ => { });
        var resizedBacking = buf.DebugBackingBuffer;
        Assert.NotSame(firstBacking, resizedBacking);
        // Old backing array must be completely zeroed after resize.
        Assert.All(firstBacking, b => Assert.Equal(0, b));

        // Finish CRLF line + start second partial line.
        buf.Feed(Encoding.UTF8.GetBytes("END\r\nPARTIAL_SECRET"), line => dispatched.Add(Encoding.UTF8.GetString(line.Span)));
        Assert.Single(dispatched);
        Assert.Equal(new string('S', 90) + "END", dispatched[0]);
        // Bytes beyond current _length ("PARTIAL_SECRET" = 14 bytes) from the 93-byte first line must already be zeroed.
        Assert.All(resizedBacking.Skip(14), b => Assert.Equal(0, b));

        // Dispose must zero remaining partial bytes as well.
        buf.Dispose();
        Assert.All(resizedBacking, b => Assert.Equal(0, b));
    }

    [Fact]
    public async Task StateChangedPreservesDeviceNamePinCountTrashCountAndMountMode()
    {
        var (t, c) = H.Make();
        t.Handler = (m, _) => m == "status"
            ? new DaemonStatus
            {
                VaultState = "unlocked",
                Mounted = true,
                MountPath = "S:",
                MountMode = "drive",
                ServerUrl = "https://vault.example",
                DeviceName = "Workstation",
                PinCount = 4,
                TrashCount = 2,
                HeadSeq = 10,
            }
            : new JsonObject();
        var vm = new VaultViewModel(c, H.Prefs());
        await vm.RefreshAsync();

        // Broadcast state_changed omits location fields and partial patches may omit counts.
        t.Emit("state_changed", new DaemonStatus { VaultState = "unlocked", Mounted = true, HeadSeq = 11 });
        Assert.Equal("Workstation", vm.Status!.DeviceName);
        Assert.Equal(4UL, vm.Status.PinCount);
        Assert.Equal(2UL, vm.Status.TrashCount);
        Assert.Equal("drive", vm.Status.MountMode);
        Assert.Equal("S:", vm.Status.MountPath);
        Assert.Equal("https://vault.example", vm.Status.ServerUrl);

        // Unmounted broadcast clears MountPath and MountMode.
        t.Emit("state_changed", new DaemonStatus { VaultState = "unlocked", Mounted = false, HeadSeq = 12 });
        Assert.Null(vm.Status!.MountPath);
        Assert.Null(vm.Status.MountMode);

        Assert.Equal("Too many requests. Please wait a moment and try again.", VaultViewModel.UserMessage(DaemonErrorCodes.RateLimited));
    }

    [Fact]
    public void SafeUtf8TrimsIncompleteTrailingCodepointsOnlyWhenTruncated()
    {
        // Thai "กข" (E0 B8 81 E0 B8 82) + 4-byte emoji 🔒 (F0 9F 94 92)
        var full = Encoding.UTF8.GetBytes("กข🔒");
        Assert.Equal(10, full.Length);
        Assert.Equal("กข🔒", VaultBrowserViewModel.DecodeSafeUtf8(full, truncated: true));

        // Cut 1, 2, or 3 bytes off the 4-byte emoji -> trims cleanly to "กข" with zero U+FFFD
        for (var cut = 1; cut <= 3; cut++)
        {
            var s = VaultBrowserViewModel.DecodeSafeUtf8(full.AsSpan(0, full.Length - cut), truncated: true);
            Assert.Equal("กข", s);
            Assert.DoesNotContain('\uFFFD', s);
        }

        // Cut 1 or 2 bytes off 3-byte Thai 'ข' -> trims cleanly to "ก"
        Assert.Equal("ก", VaultBrowserViewModel.DecodeSafeUtf8(full.AsSpan(0, 5), truncated: true));
        Assert.Equal("ก", VaultBrowserViewModel.DecodeSafeUtf8(full.AsSpan(0, 4), truncated: true));
    }

    [Fact]
    public void ReservedTrashDirRejectedAtRootOnly()
    {
        Assert.NotNull(VaultBrowserViewModel.ValidateName(".ssync-trash", isRoot: true));
        Assert.NotNull(VaultBrowserViewModel.ValidateName(".SSYNC-TRASH", isRoot: true));
        Assert.Null(VaultBrowserViewModel.ValidateName(".ssync-trash", isRoot: false));
    }

    [Fact]
    public void ModernExplorerModelPresentersFormatCategoriesSizesAndBadges()
    {
        var dir = H.Dir("d1", "Projects");
        Assert.Equal("Folder", dir.KindLabel);
        Assert.Equal("—", dir.FormattedSize);
        Assert.Equal("#D97706", dir.CategoryAccentHex);

        var photo = new VaultNode { Id = "p1", Name = "sunset.webp", Size = 2_621_440, Pin = "direct", Local = "pinned" };
        Assert.True(photo.IsImage);
        Assert.Equal("Image", photo.KindLabel);
        Assert.Equal("2.5 MB", photo.FormattedSize);
        Assert.True(photo.IsPinned);
        Assert.Equal("Available Offline", photo.LocalBadge);

        var job = new DurableTransferJob(7, "running", VaultNode.RootId, "clip.mp4", 10_485_760, 5_242_880);
        Assert.Equal("Running", job.StateBadge);
        Assert.Equal(0.5, job.ProgressFraction, 3);
        Assert.Contains("5 MB / 10 MB", job.ProgressSummary);
    }

    [Fact]
    public void DeleteUnconfiguredRemovesOnlyEmptySecondaryProfiles()
    {
        var unconfigured = new HostProfile(Guid.NewGuid());
        unconfigured.Prepare();
        Assert.True(Directory.Exists(unconfigured.StatePath!));
        Assert.False(unconfigured.IsConfigured);
        unconfigured.DeleteUnconfigured();
        Assert.False(Directory.Exists(Path.GetDirectoryName(unconfigured.StatePath!)!));

        var configured = new HostProfile(Guid.NewGuid());
        configured.Prepare();
        try
        {
            File.WriteAllBytes(Path.Combine(configured.StatePath!, "header"), new byte[] { 1 });
            File.WriteAllBytes(Path.Combine(configured.StatePath!, "store.db"), new byte[] { 1 });
            Assert.True(configured.IsConfigured);
            configured.DeleteUnconfigured();
            Assert.True(Directory.Exists(configured.StatePath!));
        }
        finally
        {
            Directory.Delete(Path.GetDirectoryName(configured.StatePath!)!, recursive: true);
        }
    }

    [Fact]
    public async Task TrashVersionHistoryPaginationAndAtomicExportWorkEndToEnd()
    {
        var (t, c) = H.Make();
        var page1 = Enumerable.Range(0, 2).Select(i => H.File($"f{i}", $"doc{i}.txt")).ToList();
        var page2 = new List<VaultNode> { H.File("f2", "doc2.txt") };
        t.Handler = (m, p) => m switch
        {
            "list_children" => p["offset"]!.GetValue<uint>() == 0 ? new NodePage(page1, 3) : new NodePage(page2, 3),
            "ancestors" => new NodeList(new()),
            "search" => new NodePage(new() { H.File("f0", "doc0.txt") }, 2),
            "trash_nodes" => new TrashNodesResult(1, 5),
            "list_trash" => new TrashPage(new() { new TrashItem(H.File("f0", "doc0.txt"), VaultNode.RootId, "/", 5, 1_700_000_000_000) }, 1),
            "list_deleted_nodes" => new DeletedNodePage(new() { new DeletedVaultNode("del1", "old.txt", "file", 12, 1_700_000_000_000, 6, 1_700_000_001_000, "PC", VaultNode.RootId, "/", 2) }, 1),
            "restore_trash_nodes" => new RestoreTrashNodesResult(new() { H.File("f0", "doc0.txt") }, 7),
            "purge_trash_nodes" => new PurgeTrashNodesResult(1, 8),
            "empty_trash" => new EmptyTrashResult(1, 9),
            "list_node_versions" => new NodeVersionList(new()
            {
                new VaultNodeVersion("f1", 2, 11, "put", "doc1.txt", VaultNode.RootId, "/", "file", 5, 100, 100, "PC", IsCurrentHead: true, Lifecycle: "live"),
                new VaultNodeVersion("f1", 1, 10, "put", "doc1.txt", VaultNode.RootId, "/", "file", 5, 90, 90, "PC", IsCurrentHead: false, Lifecycle: "live"),
            }, 10),
            "read_node_version_preview" => new FilePreviewResult(Convert.ToBase64String(Encoding.UTF8.GetBytes("hello")), 5, "text/plain", false),
            "restore_node_version" => H.File("f1", "doc1.txt"),
            "export_node_version" => WriteExport(p["dest_path"]!.GetValue<string>(), "restored-content"),
            _ => new JsonObject(),
        };
        static JsonObject WriteExport(string path, string text)
        {
            File.WriteAllText(path, text);
            return new JsonObject { ["ok"] = true };
        }

        var vm = new VaultBrowserViewModel(c);
        await vm.RefreshAsync();
        Assert.True(vm.HasMoreItems);
        Assert.True(await vm.LoadMoreItemsAsync());
        Assert.Equal(3, vm.Items.Count);
        Assert.False(vm.HasMoreItems);

        // Cut f0, then trash f0 -> _cut must be pruned automatically.
        vm.ToggleSelection("f0");
        vm.CutSelection();
        Assert.True(vm.HasCut);
        Assert.True(await vm.TrashSelectionAsync());
        Assert.False(vm.HasCut);
        Assert.Equal("f0", t.Last("trash_nodes")["ids"]![0]!.GetValue<string>());

        // Trash & Deleted History load and actions.
        Assert.True(await vm.RefreshTrashAsync());
        Assert.Single(vm.TrashItems);
        Assert.Single(vm.DeletedNodes);
        Assert.True(await vm.RestoreTrashAsync(new[] { "f0" }));
        Assert.True(await vm.PurgeTrashAsync(new[] { "f0" }));
        Assert.True(await vm.EmptyTrashAsync());

        // Version history load, preview, atomic overwrite export, and restore.
        Assert.True(await vm.LoadNodeVersionsAsync("f1"));
        Assert.Equal(2, vm.NodeVersions.Count);
        Assert.Equal(10u, vm.VersionHistoryLimit);
        Assert.True(await vm.OpenVersionPreviewAsync("f1", "doc1.txt", vm.NodeVersions[1]));
        Assert.Equal("hello", vm.VersionPreview!.Text);

        var tempDir = Path.Combine(Path.GetTempPath(), "ssync-ver-exp-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(tempDir);
        try
        {
            var destFile = Path.Combine(tempDir, "doc1.v1.txt");
            File.WriteAllText(destFile, "previous-existing-file");
            Assert.True(await vm.ExportNodeVersionAsync("f1", 1, destFile));
            Assert.Equal("restored-content", File.ReadAllText(destFile));
            Assert.Single(Directory.GetFiles(tempDir)); // sibling temp file moved/cleaned

            if (!OperatingSystem.IsWindows())
            {
                var victim = Path.Combine(tempDir, "victim.txt");
                File.WriteAllText(victim, "untouched");
                var link = Path.Combine(tempDir, "link.txt");
                File.CreateSymbolicLink(link, victim);
                Assert.False(await vm.ExportNodeVersionAsync("f1", 1, link));
                Assert.Equal("untouched", File.ReadAllText(victim));
            }
        }
        finally
        {
            Directory.Delete(tempDir, recursive: true);
        }

        // Restoring a version invalidates cached thumbnails for that node.
        vm.Thumbnails.Put("f1:100:5", new byte[] { 1, 2, 3 });
        Assert.True(await vm.RestoreNodeVersionAsync("f1", 1));
        Assert.Equal(0, vm.Thumbnails.Count);

        // WipeMemory clears VersionPreview, TrashItems, DeletedNodes, and NodeVersions.
        vm.WipeMemory();
        Assert.Null(vm.VersionPreview);
        Assert.Empty(vm.TrashItems);
        Assert.Empty(vm.DeletedNodes);
        Assert.Empty(vm.NodeVersions);
    }
}
