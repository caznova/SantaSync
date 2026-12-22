using System.Buffers;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;
using SsyncWinCore;

namespace SsyncWinCore.Tests;

/// Deterministic in-process helper: records every request line and answers via a handler.
public sealed class MockDaemonTransport : IDaemonTransport
{
    public readonly List<JsonObject> Sent = new();
    public Func<string, JsonObject, object?> Handler = (_, _) => new JsonObject();
    public bool Hold;
    public readonly List<(ulong Id, string Method)> Held = new();
    public event Action<ReadOnlyMemory<byte>>? LineReceived;
    public event Action<string>? Terminated;

    public Task StartAsync(CancellationToken ct = default) => Task.CompletedTask;

    /// Test-side only: request bytes are decoded into `Sent` for assertions.
    public Task SendLineAsync(ReadOnlyMemory<byte> line, CancellationToken ct = default)
    {
        Assert.Equal((byte)'\n', line.Span[^1]);
        Assert.Equal(-1, line.Span[..^1].IndexOf((byte)'\n'));
        var o = JsonNode.Parse(Encoding.UTF8.GetString(line.Span[..^1]))!.AsObject();
        Sent.Add(o);
        var id = o["id"]!.GetValue<ulong>();
        var method = o["method"]!.GetValue<string>();
        if (Hold) { Held.Add((id, method)); return Task.CompletedTask; }
        Reply(id, method, o["params"]!.AsObject());
        return Task.CompletedTask;
    }

    private void Deliver(string json)
    {
        var line = Encoding.UTF8.GetBytes(json);
        LineReceived?.Invoke(line);
        Array.Clear(line); // mirror the real transport: line bytes die with the dispatch
    }

    public void Reply(ulong id, string method, JsonObject p)
    {
        object? r;
        try { r = Handler(method, p); }
        catch (DaemonException e)
        {
            var err = new JsonObject { ["code"] = e.Code, ["message"] = e.Message };
            if (e.RetryAfterMs is { } ms) err["retry_after_ms"] = ms;
            Deliver(new JsonObject { ["id"] = id, ["ok"] = false, ["error"] = err }.ToJsonString());
            return;
        }
        var node = r as JsonNode ?? JsonSerializer.SerializeToNode(r ?? new { }, NdjsonCodec.Json);
        Deliver(new JsonObject { ["id"] = id, ["ok"] = true, ["result"] = node }.ToJsonString());
    }

    public void ReleaseHeld()
    {
        foreach (var (id, m) in Held.ToArray()) Reply(id, m, new JsonObject());
        Held.Clear();
    }

    public void Emit(string ev, object data) =>
        Deliver(new JsonObject { ["event"] = ev, ["data"] = JsonSerializer.SerializeToNode(data, NdjsonCodec.Json) }.ToJsonString());

    public void Kill() => Terminated?.Invoke("gone");
    public ValueTask DisposeAsync() => ValueTask.CompletedTask;
    public IEnumerable<string> Methods => Sent.Select(s => s["method"]!.GetValue<string>());
    public JsonObject Last(string method) => Sent.Last(s => s["method"]!.GetValue<string>() == method)["params"]!.AsObject();
}

sealed class FakeKeyStore : ISessionKeyStore
{
    public byte[]? Key;
    public bool ThrowOnDelete;
    public bool HasKey => Key != null;
    public void Save(ReadOnlySpan<byte> key) => Key = key.ToArray();
    public Task<byte[]?> LoadAsync(string reason) => Task.FromResult(Key?.ToArray());
    public void Delete() { if (ThrowOnDelete) throw new IOException("locked file"); Key = null; }
}

static class H
{
    public static (MockDaemonTransport T, DaemonClient C) Make()
    {
        var t = new MockDaemonTransport();
        return (t, new DaemonClient(t));
    }

    public static VaultNode File(string id, string name, ulong size = 10, bool thumb = false) => new() { Id = id, Name = name, Size = size, HasThumb = thumb };
    public static VaultNode Dir(string id, string name) => new() { Id = id, Name = name, Kind = "dir" };
    public static string B64(params byte[] b) => Convert.ToBase64String(b);
    public static AppPreferences Prefs() => AppPreferences.Load(Path.Combine(Path.GetTempPath(), "ssync-test-" + Guid.NewGuid().ToString("N"), "p.json"));
}

public class CodecTests
{
    private static string Text(ArrayBufferWriter<byte> b) => Encoding.UTF8.GetString(b.WrittenMemory.Span);
    private static IncomingMessage Decode(string s) => NdjsonCodec.DecodeLine(Encoding.UTF8.GetBytes(s));

    [Fact]
    public void EncodesExactRequestLine()
    {
        var line = Text(NdjsonCodec.EncodeRequest(7, new DaemonRequest("get_node", new JsonObject { ["id"] = "abc" })));
        Assert.Equal("{\"id\":7,\"method\":\"get_node\",\"params\":{\"id\":\"abc\"}}\n", line);
    }

    [Fact]
    public void EncodesEmptyParamsObject() =>
        Assert.Equal("{\"id\":1,\"method\":\"status\",\"params\":{}}\n", Text(NdjsonCodec.EncodeRequest(1, new DaemonRequest("status"))));

    [Fact]
    public void NonAsciiNamesStayOnOneLine()
    {
        var line = Text(NdjsonCodec.EncodeRequest(2, new DaemonRequest("create_folder", new JsonObject { ["name"] = "รูป\nภาพ" })));
        Assert.Single(line.Split('\n', StringSplitOptions.RemoveEmptyEntries));
        Assert.Contains("รูป", line);
    }

    [Fact]
    public void SessionKeyRoundTripsWithoutStrings()
    {
        var key = Enumerable.Range(1, 32).Select(i => (byte)i).ToArray();
        var req = Text(NdjsonCodec.EncodeSessionKeyRequest(9, key, "S:", true, "drive"));
        Assert.Contains("\"method\":\"unlock_session_key\"", req);
        var response = "{\"id\":9,\"ok\":true,\"result\":{\"session_key_b64\":\"" + Convert.ToBase64String(key) + "\"}}";
        Assert.True(NdjsonCodec.TryDecodeSecretResponse(Encoding.UTF8.GetBytes(response), out var id, out var decoded));
        Assert.Equal(9UL, id);
        Assert.Equal(key, decoded);
        Assert.False(NdjsonCodec.TryDecodeSecretResponse(Encoding.UTF8.GetBytes("{\"id\":9,\"ok\":true,\"result\":{}}"), out _, out _));
        Assert.False(NdjsonCodec.TryDecodeSecretResponse(Encoding.UTF8.GetBytes("{\"id\":9,\"ok\":false,\"error\":{}}"), out _, out _));
    }

    [Fact]
    public void DecodesSuccessReply()
    {
        var m = Assert.IsType<IncomingMessage.Response>(Decode("{\"id\":3,\"ok\":true,\"result\":{\"head_seq\":9}}\r\n"));
        Assert.Equal(3UL, m.Id);
        Assert.Equal(9, m.Result!.Value.GetProperty("head_seq").GetInt32());
    }

    [Fact]
    public void DecodesErrorWithClampedRetryAfter()
    {
        var m = Assert.IsType<IncomingMessage.Response>(Decode("{\"id\":4,\"ok\":false,\"error\":{\"code\":\"upload_busy\",\"message\":\"busy\",\"retry_after_ms\":99999999}}"));
        Assert.Equal(DaemonErrorCodes.UploadBusy, m.Error!.Code);
        Assert.Equal(DaemonException.MaxRetryAfterMs, m.Error.RetryAfterMs);
    }

    [Fact]
    public void RetryAfterIgnoredForOtherCodes()
    {
        var m = (IncomingMessage.Response)Decode("{\"id\":4,\"ok\":false,\"error\":{\"code\":\"network\",\"message\":\"x\",\"retry_after_ms\":5}}");
        Assert.Null(m.Error!.RetryAfterMs);
    }

    [Fact]
    public void ErrorReplyWithoutErrorIsProtocol()
    {
        var m = (IncomingMessage.Response)Decode("{\"id\":5,\"ok\":false}");
        Assert.Equal(DaemonErrorCodes.Protocol, m.Error!.Code);
    }

    [Theory]
    [InlineData("state_changed")]
    [InlineData("sync_update")]
    [InlineData("upload_progress")]
    [InlineData("export_progress")]
    [InlineData("mount_changed")]
    [InlineData("durable_transfers_changed")]
    [InlineData("durable_transfer_progress")]
    [InlineData("error")]
    public void DecodesEvents(string name)
    {
        var e = Assert.IsType<IncomingMessage.Event>(Decode($"{{\"event\":\"{name}\",\"data\":{{\"x\":1}}}}"));
        Assert.Equal(name, e.Value.Name);
        Assert.Contains(name, DaemonEvent.Known);
    }

    [Theory]
    [InlineData("not json")]
    [InlineData("[1,2]")]
    [InlineData("{\"ok\":true}")]
    [InlineData("{\"id\":true,\"ok\":true}")]
    [InlineData("{\"id\":1}")]
    public void RejectsMalformedLines(string line) => Assert.Throws<NdjsonFormatException>(() => Decode(line));

    [Fact]
    public void RequestToStringNeverLeaksSecrets()
    {
        var r = new DaemonRequest("unlock_password", new JsonObject { ["password"] = "hunter2", ["token"] = "tok", ["recovery_key"] = "RK" });
        var s = r.ToString();
        Assert.Equal("DaemonRequest(unlock_password)", s);
        Assert.DoesNotContain("hunter2", new InitVaultResult("SECRETKEY").ToString() + s);
        Assert.DoesNotContain("busy-secret", new DaemonException("x", "busy-secret").ToString());
    }

    [Fact]
    public void MethodTableIsCompleteAndUnique()
    {
        Assert.True(DaemonRequest.AllMethods.Length >= 70);
        Assert.Equal(DaemonRequest.AllMethods.Length, DaemonRequest.AllMethods.Distinct().Count());
        Assert.DoesNotContain("gc_declare", DaemonRequest.AllMethods);
        Assert.DoesNotContain("gc_declare_discard", DaemonRequest.AllMethods);
    }
}

public class ClientTests
{
    [Fact]
    public async Task MultiplexesOutOfOrderReplies()
    {
        var (t, c) = H.Make();
        t.Hold = true;
        var a = c.StatusAsync();
        var b = c.GetNodeAsync("n1");
        t.Handler = (m, _) => m == "status" ? new DaemonStatus { VaultState = "locked" } : H.File("n1", "a.txt");
        var held = t.Held.ToArray();
        t.Held.Clear();
        t.Reply(held[1].Id, held[1].Method, new());
        Assert.Equal("a.txt", (await b).Name);
        Assert.False(a.IsCompleted);
        t.Reply(held[0].Id, held[0].Method, new());
        Assert.Equal("locked", (await a).VaultState);
    }

    [Fact]
    public async Task ErrorReplyThrowsTypedException()
    {
        var (t, c) = H.Make();
        t.Handler = (_, _) => throw new DaemonException(DaemonErrorCodes.WrongPassword, "no");
        var e = await Assert.ThrowsAsync<DaemonException>(() => c.UnlockPasswordAsync("pw", "S:", true, MountMode.Drive));
        Assert.Equal(DaemonErrorCodes.WrongPassword, e.Code);
    }

    [Fact]
    public async Task TerminationFailsPendingRequests()
    {
        var (t, c) = H.Make();
        t.Hold = true;
        var p = c.StatusAsync();
        t.Kill();
        var e = await Assert.ThrowsAsync<DaemonException>(() => p);
        Assert.Equal(DaemonErrorCodes.Transport, e.Code);
    }

    [Fact]
    public async Task ParamsMatchWireContractAcrossGroups()
    {
        var (t, c) = H.Make();
        t.Handler = (_, _) => new JsonObject { ["items"] = new JsonArray(), ["total"] = 0, ["jobs"] = new JsonArray() };
        await c.ConfigureAndJoinAsync("https://h", "tok", "pc", "pw", true);
        Assert.True(t.Last("configure_and_join")["trust_checkpoint"]!.GetValue<bool>());
        await c.ListChildrenAsync("p", SortKey.TakenAt, true, 0, 50);
        Assert.Equal("taken_at", t.Last("list_children")["sort"]!.GetValue<string>());
        await c.UploadFileAsync("C:\\a.jpg", "p", null, null, ConflictPolicy.KeepBoth, true, "j");
        var up = t.Last("upload_file");
        Assert.Equal("keep_both", up["conflict_policy"]!.GetValue<string>());
        Assert.False(up.ContainsKey("remote_dir"));
        await c.SetTransferPolicyAsync(false, true, new[] { new TransferWindow(60, 120) });
        Assert.Equal(120, t.Last("set_transfer_policy")["windows"]![0]!["end_minute"]!.GetValue<int>());
        await c.GcDeclareDiscardExactAsync(new GcPendingSnapshot("s", "g", "m", "r", 5));
        Assert.Equal("r", t.Last("gc_declare_discard_exact")["request_id"]!.GetValue<string>());
        await c.ChangePasswordAsync(null, "RK", "newpass12");
        Assert.False(t.Last("change_password").ContainsKey("current_password"));
        await c.MountAsync("S:", MountMode.Drive);
        Assert.Equal("drive", t.Last("mount")["mount_mode"]!.GetValue<string>());
        await c.SetActiveFolderAsync(null);
        Assert.Empty(t.Last("set_active_folder"));
        await c.TransferCancelAsync(42);
        Assert.Equal(42UL, t.Last("transfer_cancel")["job_id"]!.GetValue<ulong>());
        Assert.All(t.Methods, m => Assert.Contains(m, DaemonRequest.AllMethods));
    }

    [Fact]
    public async Task EventsAreForwarded()
    {
        var (t, c) = H.Make();
        DaemonEvent? got = null;
        c.EventReceived += e => got = e;
        t.Emit("upload_progress", new UploadProgress("j", "uploading", 1, 2, 3, 4, 5));
        Assert.Equal(4UL, got!.As<UploadProgress>().BytesTotal);
        await Task.CompletedTask;
    }
}

public class RangeStreamTests
{
    static (VaultRangeStream S, List<(ulong, uint)> Calls) Make(byte[] data, int chunk = 4, int max = 2)
    {
        var calls = new List<(ulong, uint)>();
        var s = new VaultRangeStream((o, l, _) =>
        {
            calls.Add((o, l));
            var len = (int)Math.Min(l, (ulong)data.Length - o);
            return Task.FromResult(new FileRangeResult(Convert.ToBase64String(data, (int)o, len), o, (ulong)data.Length, "x", o + (ulong)len >= (ulong)data.Length));
        }, data.Length, chunk, max);
        return (s, calls);
    }

    [Fact]
    public void ReadsSeeksAndBoundsWindow()
    {
        var data = Enumerable.Range(0, 20).Select(i => (byte)i).ToArray();
        var (s, calls) = Make(data);
        var all = new MemoryStream();
        s.CopyTo(all);
        Assert.Equal(data, all.ToArray());
        Assert.Equal(2, s.CachedChunkCount);
        s.Seek(-3, SeekOrigin.End);
        var b = new byte[10];
        Assert.Equal(3, s.Read(b, 0, 10));
        Assert.Equal(new byte[] { 17, 18, 19 }, b[..3]);
        Assert.Equal(0, s.Read(b, 0, 10));
        s.Position = 5;
        Assert.Equal(3, s.Read(b, 0, 10));
        Assert.Equal(5, b[0]);
        Assert.True(s.CachedChunkCount <= 2);
    }

    [Fact]
    public async Task ZeroesBuffersOnDispose()
    {
        var (s, _) = Make(Enumerable.Repeat((byte)0xAB, 8).ToArray());
        var b = new byte[8];
        await s.ReadExactlyAsync(b);
        var held = s.DebugBuffers.ToList();
        Assert.Contains(held, h => h.Any(x => x == 0xAB));
        s.Dispose();
        Assert.All(held, h => Assert.All(h, x => Assert.Equal(0, x)));
        Assert.Throws<ObjectDisposedException>(() => s.Read(b, 0, 1));
    }

    [Fact]
    public void WritesAreRejected()
    {
        var (s, _) = Make(new byte[4]);
        Assert.False(s.CanWrite);
        Assert.Throws<NotSupportedException>(() => s.Write(new byte[1], 0, 1));
    }
}

public class VaultViewModelTests
{
    static (MockDaemonTransport T, VaultViewModel Vm, FakeKeyStore K) Make(string state = "not_configured")
    {
        var (t, c) = H.Make();
        var k = new FakeKeyStore();
        var vm = new VaultViewModel(c, H.Prefs(), k);
        var current = state;
        t.Handler = (m, p) => m switch
        {
            "status" => new DaemonStatus { VaultState = current },
            "init_vault" => new InitVaultResult(new string('A', 52)),
            "unlock_password" or "unlock_session_key" or "unlock_recovery_key" => (current = "unlocked") is var _ ? new JsonObject() : null,
            "lock" => (current = "locked") is var _ ? new JsonObject() : null,
            "export_session_key" => new JsonObject { ["session_key_b64"] = Convert.ToBase64String(new byte[32]) },
            "rotate_recovery_key" => new RecoveryKeyResult(new string('B', 52)),
            _ => new JsonObject(),
        };
        return (t, vm, k);
    }

    [Fact]
    public async Task CreateVaultShowsRecoveryKeyAndPreservesItUntilConfirmed()
    {
        var (t, vm, _) = Make();
        vm.ServerUrl = "https://h"; vm.Token = "tok"; vm.Password = "password1"; vm.ConfirmPassword = "password1";
        Assert.True(await vm.CreateVaultAsync());
        Assert.Equal(52, vm.PendingRecoveryKey!.Length);
        Assert.Equal("", vm.Password);
        t.Emit("state_changed", new DaemonStatus { VaultState = "unlocked" });
        Assert.Equal(AppScreen.RecoveryKey, vm.Screen);
        Assert.NotNull(vm.PendingRecoveryKey);
        Assert.False(await vm.FinishRecoveryKeyAsync());
        Assert.NotNull(vm.PendingRecoveryKey);
        vm.RecoveryKeyConfirmed = true;
        Assert.True(await vm.FinishRecoveryKeyAsync());
        Assert.Null(vm.PendingRecoveryKey);
    }

    [Fact]
    public async Task CreateVaultRejectsMismatchedPasswords()
    {
        var (t, vm, _) = Make();
        vm.Password = "password1"; vm.ConfirmPassword = "password2";
        Assert.False(await vm.CreateVaultAsync());
        Assert.DoesNotContain("init_vault", t.Methods);
    }

    [Fact]
    public async Task UnlockPasswordStoresSessionKeyWhenHelloEnabled()
    {
        var (t, vm, k) = Make("locked");
        vm.Preferences.RememberWithWindowsHello = true;
        vm.Password = "pw";
        Assert.True(await vm.UnlockWithPasswordAsync());
        Assert.Equal(AppScreen.Dashboard, vm.Screen);
        Assert.Equal(32, k.Key!.Length);
        Assert.Equal("S:", t.Last("unlock_password")["mount_path"]!.GetValue<string>());
        Assert.Equal("", vm.Password);
    }

    [Fact]
    public async Task WrongPasswordShowsMessage()
    {
        var (t, vm, _) = Make("locked");
        t.Handler = (_, _) => throw new DaemonException(DaemonErrorCodes.WrongPassword, "x");
        Assert.False(await vm.UnlockWithPasswordAsync());
        Assert.Equal("Incorrect password or recovery key.", vm.ErrorMessage);
    }

    [Fact]
    public async Task LockRequirePasswordFailsClosedEvenWhenDeleteThrows()
    {
        var (t, vm, k) = Make("locked");
        vm.Preferences.RememberWithWindowsHello = true;
        vm.Password = "pw";
        await vm.UnlockWithPasswordAsync();
        k.ThrowOnDelete = true;
        await vm.LockAsync(requirePassword: true);
        Assert.True(vm.Preferences.LockedMark);
        Assert.True(k.HasKey);
        Assert.False(vm.CanUseWindowsHello);
        Assert.False(await vm.UnlockWithWindowsHelloAsync());
        Assert.DoesNotContain("unlock_session_key", t.Methods);
        Assert.Equal(AppScreen.Locked, vm.Screen);
    }

    [Fact]
    public async Task HelloUnlockUsesSessionKeyAfterPlainLock()
    {
        var (t, vm, _) = Make("locked");
        vm.Preferences.RememberWithWindowsHello = true;
        vm.Password = "pw";
        await vm.UnlockWithPasswordAsync();
        await vm.LockAsync();
        Assert.True(await vm.UnlockWithWindowsHelloAsync());
        Assert.Equal(44, t.Last("unlock_session_key")["session_key_b64"]!.GetValue<string>().Length);
    }

    [Fact]
    public async Task ChangePasswordRequiresExactlyOneAuth()
    {
        var (t, vm, _) = Make("unlocked");
        Assert.False(await vm.ChangePasswordAsync("old", "rk", "newpassword", "newpassword"));
        Assert.False(await vm.ChangePasswordAsync("old", null, "short", "short"));
        Assert.True(await vm.ChangePasswordAsync("old", null, "newpassword", "newpassword"));
        Assert.Equal("old", t.Last("change_password")["current_password"]!.GetValue<string>());
    }

    [Fact]
    public async Task RotateRecoveryKeyShowsNewKeyOnce()
    {
        var (_, vm, _) = Make("unlocked");
        Assert.True(await vm.RotateRecoveryKeyAsync("pw", null));
        Assert.Equal(new string('B', 52), vm.PendingRecoveryKey);
        Assert.Equal(AppScreen.RecoveryKey, vm.Screen);
    }
}

public class BrowserTests
{
    static (MockDaemonTransport T, VaultBrowserViewModel Vm) Make(Func<string, JsonObject, object?>? h = null, Func<long>? clock = null)
    {
        var (t, c) = H.Make();
        t.Handler = h ?? ((m, p) => m switch
        {
            "list_children" => new NodePage(new() { H.Dir("d1", "Photos"), H.File("f1", "a.txt") }, 2),
            "ancestors" => new NodeList(new()),
            "search" => new NodePage(new() { H.File("f9", p["query"]!.GetValue<string>()) }, 1),
            "thumbnail" => new ThumbnailResult(H.B64(1, 2, 3)),
            _ => new JsonObject(),
        });
        return (t, new VaultBrowserViewModel(c, clock));
    }

    [Fact]
    public async Task NavigatesWithBackAndForward()
    {
        var (t, vm) = Make();
        await vm.RefreshAsync();
        Assert.Equal(2, vm.Items.Count);
        await vm.OpenFolderAsync("d1");
        Assert.True(vm.CanGoBack);
        await vm.GoBackAsync();
        Assert.Equal(VaultNode.RootId, vm.CurrentFolderId);
        Assert.True(vm.CanGoForward);
        await vm.GoForwardAsync();
        Assert.Equal("d1", vm.CurrentFolderId);
        Assert.Equal("d1", t.Last("list_children")["parent_id"]!.GetValue<string>());
    }

    [Fact]
    public async Task SortChangeRequeries()
    {
        var (t, vm) = Make();
        vm.Sort = SortKey.Size;
        vm.Descending = true;
        await Task.Yield();
        var p = t.Last("list_children");
        Assert.Equal("size", p["sort"]!.GetValue<string>());
        Assert.True(p["descending"]!.GetValue<bool>());
    }

    [Fact]
    public async Task SearchPopulatesResults()
    {
        var (_, vm) = Make();
        vm.SearchQuery = "  cat ";
        await vm.SearchAsync();
        Assert.Equal("cat", vm.SearchResults.Single().Name);
    }

    [Fact]
    public void ThumbnailCacheIsBoundedAndZeroesEvicted()
    {
        var cache = new ThumbnailCache();
        var first = new byte[] { 9, 9 };
        cache.Put("x0", first);
        for (var i = 1; i <= 600; i++) cache.Put("x" + i, new byte[] { 1 });
        Assert.Equal(600, cache.Count);
        Assert.Null(cache.Get("x0"));
        Assert.All(first, b => Assert.Equal(0, b));
    }

    [Fact]
    public void ProfilesKeepLegacyStateAndSeparateAllHostSecrets()
    {
        var a = new HostProfile(Guid.NewGuid());
        var b = new HostProfile(Guid.NewGuid());
        Assert.Null(HostProfile.Default.StatePath);
        Assert.Equal(AppPreferences.DefaultPath, HostProfile.Default.PreferencesPath);
        Assert.NotEqual(a.StatePath, b.StatePath);
        Assert.NotEqual(a.HelloPath, b.HelloPath);
        Assert.NotEqual(a.HelloName, b.HelloName);
        Assert.NotEqual(a.PreferencesPath, b.PreferencesPath);
        Assert.Equal(a.StatePath, new HostProfile(a.Id).StatePath);
        Assert.Equal(a.Id.ToString("N"), Directory.GetParent(a.StatePath!)!.Name);
    }

    [Fact]
    public void DayGroupingPrefersLocalCaptureDateAndHandlesUnknownDates()
    {
        var date = new DateTimeOffset(2026, 1, 1, 23, 59, 0, TimeSpan.Zero);
        var file = H.File("a", "a.jpg") with { TakenAtMs = date.ToUnixTimeMilliseconds(), MtimeMs = date.AddDays(5).ToUnixTimeMilliseconds() };
        Assert.Equal(date.LocalDateTime.ToString("D"), file.DayGroup);
        Assert.Equal(date.AddDays(5).LocalDateTime.ToString("D"), (file with { TakenAtMs = null }).DayGroup);
        Assert.Equal("Unknown date", (file with { TakenAtMs = long.MaxValue, MtimeMs = 0 }).DayGroup);
        Assert.Equal("Folders", H.Dir("a", "b").DayGroup);
    }

    [Fact]
    public async Task ThumbnailsInvalidateOnChangeAndCannotRepopulateAfterClose()
    {
        var (t, vm) = Make();
        var f = H.File("a", "a.jpg", thumb: true);
        var first = await vm.GetThumbnailAsync(f);
        Assert.Same(first, await vm.GetThumbnailAsync(f));
        Assert.NotSame(first, await vm.GetThumbnailAsync(f with { MtimeMs = 1 }));
        t.Hold = true;
        var pending = vm.GetThumbnailAsync(f with { Size = 99 });
        vm.ClearThumbnails();
        t.Hold = false;
        t.ReleaseHeld();
        Assert.Null(await pending);
        Assert.Equal(0, vm.Thumbnails.Count);
        Assert.All(first!, b => Assert.Equal(0, b));
    }

    [Fact]
    public async Task LockWipesThumbnailsSynchronouslyAndDropsLateReplies()
    {
        var (t, vm) = Make();
        var thumb = await vm.GetThumbnailAsync(H.File("f1", "a.jpg", thumb: true));
        Assert.Equal(new byte[] { 1, 2, 3 }, thumb);
        t.Hold = true;
        var late = vm.GetThumbnailAsync(H.File("f2", "b.jpg", thumb: true));
        var lateList = vm.RefreshAsync();
        vm.WipeMemory();
        Assert.Equal(0, vm.Thumbnails.Count);
        Assert.All(thumb!, b => Assert.Equal(0, b));
        t.Hold = false;
        t.ReleaseHeld();
        Assert.Null(await late);
        Assert.False(await lateList);
        Assert.Equal(0, vm.Thumbnails.Count);
        Assert.Empty(vm.Items);
    }

    [Fact]
    public async Task ImagePreviewIsInMemoryAndWipedOnLock()
    {
        var (t, vm) = Make((m, _) => m == "read_file_preview" ? new FilePreviewResult(H.B64(7, 7, 7), 3, "image/png", false) : new JsonObject());
        await vm.OpenPreviewAsync(H.File("i", "p.png", 3));
        var bytes = vm.Preview!.Bytes!;
        Assert.Equal(PreviewKind.Image, vm.Preview.Kind);
        Assert.Equal((uint)VaultBrowserViewModel.MaxImagePreviewBytes, t.Last("read_file_preview")["max_bytes"]!.GetValue<uint>());
        vm.WipeMemory();
        Assert.Null(vm.Preview);
        Assert.All(bytes, b => Assert.Equal(0, b));
    }

    [Fact]
    public async Task TextPreviewCapsAt512KiBAndVideoUsesRangeStream()
    {
        var (t, vm) = Make((m, _) => m == "read_file_preview" ? new FilePreviewResult(H.B64((byte)'h', (byte)'i'), 2, "text/plain", true) : new JsonObject());
        await vm.OpenPreviewAsync(H.File("t", "n.txt"));
        Assert.Equal("hi", vm.Preview!.Text);
        Assert.True(vm.Preview.Truncated);
        Assert.Equal(512u * 1024, t.Last("read_file_preview")["max_bytes"]!.GetValue<uint>());
        await vm.OpenPreviewAsync(H.File("v", "m.mp4", 5_000_000));
        Assert.Equal(PreviewKind.Video, vm.Preview!.Kind);
        Assert.Equal(5_000_000, vm.Preview.Stream!.Length);
    }

    [Theory]
    [InlineData("", false)]
    [InlineData("..", false)]
    [InlineData("a/b", false)]
    [InlineData("a\\b", false)]
    [InlineData("Photos", false)]
    [InlineData("New Folder", true)]
    public void ValidatesNames(string name, bool ok) =>
        Assert.Equal(ok, VaultBrowserViewModel.ValidateName(name, new[] { "photos" }) == null);

    [Fact]
    public async Task CutAndPasteMovesSelection()
    {
        var (t, vm) = Make();
        await vm.RefreshAsync();
        vm.ToggleSelection("f1");
        vm.CutSelection();
        Assert.True(await vm.PasteAsync("d1"));
        Assert.Equal("d1", t.Last("move_nodes")["target_parent_id"]!.GetValue<string>());
        Assert.False(vm.HasCut);
    }

    static Func<string, JsonObject, object?> ConflictHandler() => (m, p) => m switch
    {
        "check_upload_conflicts" => new UploadConflictCheckResult("p", 2, 2,
            new() { new UploadConflictItem("C:\\a.jpg"), new UploadConflictItem("C:\\b.jpg") },
            new() { new UploadConflictItem("C:\\a.jpg", ConflictKind: "same_name") }),
        "list_children" => new NodePage(new(), 0),
        "ancestors" => new NodeList(new()),
        _ => new JsonObject(),
    };

    [Theory]
    [InlineData(ConflictPolicy.Skip, 1, null)]
    [InlineData(ConflictPolicy.Overwrite, 2, "overwrite")]
    [InlineData(ConflictPolicy.KeepBoth, 2, "keep_both")]
    public async Task ResolvesUploadConflicts(ConflictPolicy policy, int uploads, string? conflictWire)
    {
        var (t, vm) = Make(ConflictHandler());
        var n = await vm.UploadAsync(new[] { "C:\\a.jpg", "C:\\b.jpg" }, _ => Task.FromResult<ConflictPolicy?>(policy));
        Assert.Equal(uploads, n);
        var sent = t.Sent.Where(s => s["method"]!.GetValue<string>() == "upload_file").Select(s => s["params"]!.AsObject()).ToList();
        var a = sent.FirstOrDefault(s => s["local_path"]!.GetValue<string>() == "C:\\a.jpg");
        if (conflictWire == null) Assert.Null(a);
        else Assert.Equal(conflictWire, a!["conflict_policy"]!.GetValue<string>());
    }

    [Fact]
    public async Task CancelledConflictDialogUploadsNothing()
    {
        var (t, vm) = Make(ConflictHandler());
        Assert.Equal(0, await vm.UploadAsync(new[] { "C:\\a.jpg" }, _ => Task.FromResult<ConflictPolicy?>(null)));
        Assert.DoesNotContain("upload_file", t.Methods);
    }

    [Fact]
    public async Task DownloadGuardEvictsOnNoSpaceThenContinues()
    {
        var steps = 0;
        var (t, c) = H.Make();
        t.Handler = (m, p) =>
        {
            if (m == "evict_cache") return new EvictCacheResult(64 << 20);
            steps++;
            if (steps == 2) throw new DaemonException(DaemonErrorCodes.NoSpace, "full");
            return new PinProgress(DownloadedBytes: 1, RemainingBytes: 10, Done: steps >= 3);
        };
        var g = new DownloadGuard(c);
        var r = await g.RunAsync(() => true);
        Assert.True(r.Done);
        Assert.Equal(1, g.EvictionCount);
        Assert.Equal(DownloadGuard.StepBytes, t.Last("pin_download_step")["max_bytes"]!.GetValue<ulong>());
    }

    [Fact]
    public async Task DownloadGuardStopsWhenEvictionFreesNothing()
    {
        var (t, c) = H.Make();
        t.Handler = (m, _) => m == "evict_cache" ? new EvictCacheResult(0) : throw new DaemonException(DaemonErrorCodes.NoSpace, "full");
        var e = await Assert.ThrowsAsync<DaemonException>(() => new DownloadGuard(c).RunAsync(() => true));
        Assert.Equal(DaemonErrorCodes.NoSpace, e.Code);
    }

    [Fact]
    public async Task UploadBusyRetryAfterGateIsMonotonic()
    {
        long now = 1000;
        var (t, vm) = Make((m, _) => m == "transfer_run_queue" ? throw new DaemonException(DaemonErrorCodes.UploadBusy, "busy", 10_000) : new { jobs = Array.Empty<object>() }, () => now);
        Assert.False(await vm.RunQueueAsync());
        Assert.False(vm.UploadGate.CanRun);
        Assert.Equal(10, vm.UploadGate.SecondsRemaining);
        vm.UploadGate.Block(1_000);
        Assert.Equal(10, vm.UploadGate.SecondsRemaining);
        var calls = t.Methods.Count(m => m == "transfer_run_queue");
        Assert.False(await vm.RunQueueAsync());
        Assert.Equal(calls, t.Methods.Count(m => m == "transfer_run_queue"));
        now += 10_000;
        Assert.True(vm.UploadGate.CanRun);
    }

    [Fact]
    public async Task DurableQueueEnqueueAndEvents()
    {
        var (t, vm) = Make((m, _) => m switch
        {
            "transfer_enqueue" => new DurableTransferJob(1, "queued", "p", "a.jpg"),
            "transfer_list" => new DurableTransferList(new() { new DurableTransferJob(1, "queued", "p", "a.jpg") }),
            _ => new JsonObject(),
        });
        Assert.True(await vm.EnqueueAsync("C:\\x\\a.jpg"));
        Assert.Single(vm.Transfers);
        t.Emit("durable_transfers_changed", new DurableTransferList(new() { new DurableTransferJob(1, "done", "p", "a.jpg"), new DurableTransferJob(2, "queued", "p", "b") }));
        Assert.Equal(2, vm.Transfers.Count);
        Assert.True(await vm.CancelTransferAsync(2));
        Assert.Equal(2UL, t.Last("transfer_cancel")["job_id"]!.GetValue<ulong>());
    }

    [Fact]
    public void ScheduleDraftCapsAt32ValidWindows()
    {
        var d = new DurableScheduleDraft();
        Assert.NotNull(d.Add(10, 10));
        Assert.NotNull(d.Add(1500, 10));
        for (ushort i = 0; i < 32; i++) Assert.Null(d.Add(i, (ushort)(i + 100)));
        Assert.NotNull(d.Add(500, 600));
        Assert.Equal(32, d.Windows.Count);
    }

    [Fact]
    public async Task GcPendingActionIsFencedToDisplayedSnapshot()
    {
        var shown = new GcPendingSnapshot("s", "g1", "m", "r1", 5);
        var current = shown;
        var (t, vm) = Make((m, _) => m == "gc_declare_pending" ? new GcDeclarePendingResult(current) : new JsonObject());
        await vm.RefreshGcPendingAsync();
        Assert.Equal(shown, vm.GcPending);
        current = shown with { Generation = "g2" };
        Assert.False(await vm.GcActOnPendingAsync(shown, "discard"));
        Assert.DoesNotContain("gc_declare_discard_exact", t.Methods);
        Assert.Equal("g2", vm.GcPending!.Generation);
        Assert.True(await vm.GcActOnPendingAsync(vm.GcPending, "discard"));
        Assert.Equal("g2", t.Last("gc_declare_discard_exact")["generation"]!.GetValue<string>());
    }

    [Fact]
    public async Task ManagedSweepConfirmsOnlyPreviewedManifest()
    {
        var (t, vm) = Make((m, _) => m == "managed_sweep_preview" ? new JsonObject { ["supported"] = true, ["manifest"] = "man-1" } : new JsonObject());
        Assert.False(await vm.SweepConfirmAsync());
        await vm.SweepPreviewAsync();
        Assert.True(await vm.SweepConfirmAsync());
        Assert.Equal("man-1", t.Last("managed_sweep_confirm")["manifest"]!.GetValue<string>());
        Assert.Null(vm.SweepManifest);
    }
}

public class PairingAndFolderSyncTests
{
    [Fact]
    public async Task ClaimsBeforeUnlockAndUsesExistingKeyStoreAfterSuccess()
    {
        var (t, c) = H.Make();
        var pending = false;
        var unlocked = false;
        t.Handler = (method, _) => method switch
        {
            "join_with_pairing_uri" => new { Claimed = pending = true },
            "unlock_password" => new { Unlocked = unlocked = true },
            "status" => new DaemonStatus { VaultState = unlocked ? "unlocked" : pending ? "locked" : "not_configured", LastSyncAtMs = unlocked ? 1700000000000L : null },
            "export_session_key" => new { SessionKeyB64 = Convert.ToBase64String(new byte[32]) },
            _ => new { },
        };
        var prefs = H.Prefs();
        prefs.RememberWithWindowsHello = true;
        var keys = new FakeKeyStore();
        var vm = new VaultViewModel(c, prefs, keys) { DeviceName = "Studio", Password = "vault password" };
        const string link = "ssync://pair?u=https%3A%2F%2Fvault.invalid&c=1234";
        Assert.True(await vm.JoinWithPairingLinkAsync(link));
        Assert.Equal(new[] { "join_with_pairing_uri", "status", "unlock_password", "export_session_key", "status", "sync_now" }, t.Methods);
        Assert.Equal(link, t.Last("join_with_pairing_uri")["pairing_uri"]!.GetValue<string>());
        Assert.Equal("Studio", t.Last("join_with_pairing_uri")["device_name"]!.GetValue<string>());
        Assert.Null(t.Last("join_with_pairing_uri")["password"]);
        Assert.Equal("vault password", t.Last("unlock_password")["password"]!.GetValue<string>());
        Assert.Equal("", vm.Password);
        Assert.Equal(AppScreen.Dashboard, vm.Screen);
        Assert.True(keys.HasKey);
        Assert.Equal(1700000000000L, vm.Status!.LastSyncAtMs);
        Assert.NotEqual("Never", vm.LastSyncTime);
        t.Emit("state_changed", new { VaultState = "locked" });
        Assert.Null(vm.Status.LastSyncAtMs);
        Assert.Equal("Never", vm.LastSyncTime);
    }

    [Fact]
    public async Task PairingPasswordRetryDoesNotClaimTheOneTimeLinkAgain()
    {
        var (t, c) = H.Make();
        var unlocked = false;
        t.Handler = (method, p) => method switch
        {
            "unlock_password" when p["password"]!.GetValue<string>() == "wrong" => throw new DaemonException(DaemonErrorCodes.WrongPassword, ""),
            "unlock_password" => new { Unlocked = unlocked = true },
            "status" => new { VaultState = unlocked ? "unlocked" : "locked" },
            _ => new { },
        };
        var vm = new VaultViewModel(c, H.Prefs()) { Password = "wrong" };
        Assert.False(await vm.JoinWithPairingLinkAsync("ssync://pair?u=https%3A%2F%2Fvault.invalid&c=1234"));
        Assert.Equal(AppScreen.Locked, vm.Screen);
        Assert.True(vm.PairingAwaitingPassword);
        vm.Password = "correct";
        Assert.True(await vm.UnlockWithPasswordAsync());
        Assert.False(vm.PairingAwaitingPassword);
        Assert.Single(t.Methods, m => m == "join_with_pairing_uri");
    }

    [Fact]
    public async Task DeviceCommandsDecodePairingAndActivityAndOnlyRevokeOtherDevices()
    {
        var (t, c) = H.Make();
        var me = new RegisteredDevice("a", "Studio", "rw", null, 1700000000000, true, true);
        var other = new RegisteredDevice("b", "Laptop", "ro", null, null, false, true);
        var revoked = false;
        t.Handler = (method, _) => method switch
        {
            "create_device_pairing" => new { Uri = "secret-link", PairingId = "p", PairingCode = "secret", ExpiresAtMs = 1700000000000, Role = "ro", Width = 1, Modules = new[] { true } },
            "list_devices" => new { Devices = revoked ? new[] { me } : new[] { me, other } },
            "revoke_device" => new { Revoked = revoked = true },
            _ => throw new InvalidOperationException(method),
        };
        var vm = new VaultBrowserViewModel(c);
        var pairing = Assert.IsType<DevicePairing>(await vm.CreateDevicePairingAsync("ro"));
        Assert.Equal("ro", t.Last("create_device_pairing")["role"]!.GetValue<string>());
        Assert.True(Assert.Single(pairing.Modules));
        Assert.Equal("secret-link", pairing.Uri);
        Assert.DoesNotContain("secret", pairing.ToString());
        Assert.True(await vm.RefreshDevicesAsync());
        Assert.Equal("Studio (This PC)", vm.Devices[0].DisplayName);
        Assert.Equal(1700000000000UL, vm.Devices[0].LastSyncAtMs);
        Assert.NotEqual("Never", vm.Devices[0].LastSyncTime);
        Assert.Equal("Never", vm.Devices[1].LastSyncTime);
        Assert.False(await vm.RevokeDeviceAsync(vm.Devices[0]));
        Assert.True(await vm.RevokeDeviceAsync(vm.Devices[1]));
        Assert.Equal("b", t.Last("revoke_device")["device_id"]!.GetValue<string>());
        Assert.Single(vm.Devices);
        vm.WipeMemory();
        Assert.Empty(vm.Devices);
    }

    [Fact]
    public async Task FolderCommandsSendTwoWayConfigurationAndRefreshRunState()
    {
        var (t, c) = H.Make();
        SyncFolder? folder = null;
        t.Handler = (method, p) => method switch
        {
            "upsert_sync_folder" => folder = p.Deserialize<SyncFolder>(NdjsonCodec.Json),
            "run_sync_folder" => folder = folder! with { LastSyncAtMs = 1700000000000, LastStatus = "OK" },
            "set_sync_folder_enabled" => folder = folder! with { Enabled = p["enabled"]!.GetValue<bool>() },
            "remove_sync_folder" => folder = null,
            "list_sync_folders" => new { Folders = folder == null ? Array.Empty<SyncFolder>() : new[] { folder } },
            _ => throw new InvalidOperationException(method),
        };
        var vm = new VaultBrowserViewModel(c);
        Assert.True(await vm.AddSyncFolderAsync(@"C:\Docs", "/work", 45));
        var saved = Assert.Single(vm.SyncFolders);
        Assert.True(saved.TwoWay);
        Assert.Equal(45UL, saved.IntervalSecs);
        Assert.Equal(@"C:\Docs ↔ /work", saved.Pair);
        Assert.True(await vm.RunSyncFolderAsync(saved));
        Assert.Equal(1700000000000L, vm.SyncFolders[0].LastSyncAtMs);
        Assert.Equal("OK", vm.SyncFolders[0].LastStatus);
        Assert.True(await vm.ToggleSyncFolderAsync(vm.SyncFolders[0]));
        Assert.False(vm.SyncFolders[0].Enabled);
        Assert.True(await vm.RemoveSyncFolderAsync(vm.SyncFolders[0]));
        Assert.Empty(vm.SyncFolders);
        Assert.Equal(saved.Id, t.Last("run_sync_folder")["id"]!.GetValue<string>());
        Assert.Equal(saved.Id, t.Last("set_sync_folder_enabled")["id"]!.GetValue<string>());
        Assert.Equal(saved.Id, t.Last("remove_sync_folder")["id"]!.GetValue<string>());
    }

    [Fact]
    public async Task ServerQuotaShowsUsageAndAcceptsOlderResponsesWithoutQuota()
    {
        var (t, c) = H.Make();
        t.Handler = (method, _) => method == "server_stats" ? new { QuotaBytes = 2048, UsedBytes = 512 } : new { };
        var vm = new VaultBrowserViewModel(c);
        Assert.True(await vm.RefreshServerAsync());
        Assert.Equal("512 B of 2 KB used", vm.ServerQuota.Summary);
        Assert.Equal(0.25, vm.ServerQuota.Fraction);
        Assert.Equal(1, new ServerQuota(2048, 4096).Fraction);
        Assert.Equal("Unknown of 2 KB used", new ServerQuota(2048).Summary);
        Assert.Equal("0 B of 0 B used", new ServerQuota(0, 0).Summary);
        t.Handler = (_, _) => new { BlobBytes = 512 };
        Assert.True(await vm.RefreshQuotaAsync());
        Assert.False(vm.ServerQuota.IsAvailable);
        Assert.Null(vm.ServerQuota.Summary);
    }
}

public class ServicesTests
{
    [Fact]
    public void PreferencesDefaultsAndRoundTripHoldNoSecrets()
    {
        var path = Path.Combine(Path.GetTempPath(), "ssync-test-" + Guid.NewGuid().ToString("N"), "p.json");
        var p = AppPreferences.Load(path);
        Assert.Equal("S:", p.MountPath);
        Assert.Equal(1UL << 30, p.SpaceReserveBytes);
        Assert.True(p.ExcludeFromScreenCapture);
        p.IdleTimeoutMinutes = 30;
        p.LockedMark = true;
        p.Save();
        var json = File.ReadAllText(path);
        foreach (var banned in new[] { "Url", "Token", "Password", "Key\"" }) Assert.DoesNotContain(banned, json);
        var q = AppPreferences.Load(path);
        Assert.True(q.LockedMark);
        Assert.Equal(30, q.IdleTimeoutMinutes);
    }

    [Fact]
    public void CorruptPreferencesFailClosed()
    {
        var dir = Path.Combine(Path.GetTempPath(), "ssync-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(dir);
        File.WriteAllText(Path.Combine(dir, "p.json"), "{oops");
        Assert.True(AppPreferences.Load(Path.Combine(dir, "p.json")).LockedMark);
    }

    [Fact]
    public void AutoLockHonoursPreferences()
    {
        var p = H.Prefs();
        var c = new AutoLockController(p) { IsUnlocked = true };
        var reasons = new List<LockReason>();
        c.LockRequested += reasons.Add;
        c.OnIdle(TimeSpan.FromMinutes(14));
        Assert.Empty(reasons);
        c.OnIdle(TimeSpan.FromMinutes(15));
        Assert.Equal(LockReason.Idle, reasons.Single());
        c.OnSleep();
        Assert.Single(reasons);
        c.IsUnlocked = true;
        p.LockOnScreenLock = false;
        c.OnScreenLock();
        Assert.Single(reasons);
        p.IdleTimeoutMinutes = 0;
        c.OnIdle(TimeSpan.FromDays(1));
        Assert.Single(reasons);
        c.OnSleep();
        Assert.Equal(LockReason.Sleep, reasons.Last());
        c.OnExit();
        Assert.Equal(LockReason.Exit, reasons.Last());
    }

    [Fact]
    public void ConcealedClipboardClearsOnlyOwnValue()
    {
        var p = new ConcealedClipboardPolicy();
        var t0 = DateTimeOffset.UnixEpoch;
        p.Arm("RECOVERY", t0);
        Assert.False(p.IsExpired(t0.AddSeconds(59)));
        Assert.True(p.IsExpired(t0.AddSeconds(60)));
        Assert.False(p.ShouldClear("user copied something else"));
        Assert.False(p.IsArmed);
        p.Arm("RECOVERY", t0);
        Assert.True(p.ShouldClear("RECOVERY"));
    }

    [Fact]
    public void BundledHelperRejectsMissingOrEscapingPaths()
    {
        var dir = Path.Combine(Path.GetTempPath(), "ssync-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(dir);
        Assert.Null(ProcessDaemonTransport.ResolveBundled(dir, "ssync-win-daemon.exe"));
        Assert.Null(ProcessDaemonTransport.ResolveBundled(dir, "../evil.exe"));
        var outside = Path.Combine(Path.GetTempPath(), "ssync-outside-" + Guid.NewGuid().ToString("N"));
        File.WriteAllText(outside, "x");
        File.CreateSymbolicLink(Path.Combine(dir, "link.exe"), outside);
        Assert.Null(ProcessDaemonTransport.ResolveBundled(dir, "link.exe"));
        File.WriteAllText(Path.Combine(dir, "ssync-win-daemon.exe"), "x");
        Assert.NotNull(ProcessDaemonTransport.ResolveBundled(dir, "ssync-win-daemon.exe"));
    }

    [Fact]
    public void FormatsBytes()
    {
        Assert.Equal("512 B", VaultBrowserViewModel.FormatBytes(512));
        Assert.Equal("1 GB", VaultBrowserViewModel.FormatBytes(1UL << 30));
    }
}
