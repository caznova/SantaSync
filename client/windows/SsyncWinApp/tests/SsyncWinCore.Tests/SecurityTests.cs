using System.Text.Json.Nodes;
using SsyncWinCore;

namespace SsyncWinCore.Tests;

sealed class LockDuringLoadStore(AppPreferences prefs) : ISessionKeyStore
{
    public bool HasKey => true;
    public void Save(ReadOnlySpan<byte> key) { }
    public Task<byte[]?> LoadAsync(string reason) { prefs.LockedMark = true; return Task.FromResult<byte[]?>(new byte[32]); }
    public void Delete() { }
}

public class SecurityTests
{
    private static string TempDir() => Path.Combine(Path.GetTempPath(), "ssync-sec-" + Guid.NewGuid().ToString("N"));

    [Fact]
    public async Task FenceDiscardsLateRepliesAndLockFencesFirst()
    {
        var (t, c) = H.Make();
        t.Handler = (_, _) => H.File("a", "secret.txt");
        t.Hold = true;
        var gen = c.Generation;
        var late = c.GetNodeAsync("a");
        c.Fence();
        Assert.Equal(gen + 1, c.Generation);
        var e = await Assert.ThrowsAsync<DaemonException>(() => late);
        Assert.Equal(DaemonErrorCodes.Locked, e.Code);
        t.ReleaseHeld(); // the daemon's late answer must go nowhere
        Assert.Equal(DaemonErrorCodes.Locked, (await Assert.ThrowsAsync<DaemonException>(() => late)).Code);

        t.Hold = true;
        var inFlight = c.GetNodeAsync("a");
        t.Hold = false;
        await c.LockAsync();
        Assert.Equal(DaemonErrorCodes.Locked, (await Assert.ThrowsAsync<DaemonException>(() => inFlight)).Code);
        Assert.Equal("lock", t.Methods.Last());
        Assert.Equal("a", (await c.GetNodeAsync("a")).Id); // new generation works normally
    }

    [Fact]
    public void SecretBufferWipesOnDispose()
    {
        var b = new SecretBuffer(64);
        b.Span.Fill(0xAB);
        var view = b.Memory;
        b.Dispose();
        Assert.All(view.ToArray(), x => Assert.Equal(0, x));
        Assert.Throws<ObjectDisposedException>(() => b.Span.Length);
        Assert.Equal(OperatingSystem.IsWindows(), b.IsPageLocked);
    }

    [Fact]
    public void PrivateDirectoryIsOwnerOnly()
    {
        var dir = TempDir();
        PrivateDirectory.Ensure(dir);
        Assert.True(Directory.Exists(dir));
        if (!OperatingSystem.IsWindows())
            Assert.Equal(UnixFileMode.UserRead | UnixFileMode.UserWrite | UnixFileMode.UserExecute, File.GetUnixFileMode(dir));
        var p = AppPreferences.Load(Path.Combine(dir, "sub", "p.json"));
        p.Save();
        if (!OperatingSystem.IsWindows())
            Assert.Equal(UnixFileMode.UserRead | UnixFileMode.UserWrite | UnixFileMode.UserExecute, File.GetUnixFileMode(Path.Combine(dir, "sub")));
    }

    [Fact]
    public void UnreadablePreferencesFailClosed()
    {
        if (OperatingSystem.IsWindows()) return;
        var dir = TempDir();
        Directory.CreateDirectory(dir);
        var path = Path.Combine(dir, "p.json");
        File.WriteAllText(path, "{}");
        File.SetUnixFileMode(path, UnixFileMode.None);
        Assert.True(AppPreferences.Load(path).LockedMark);
    }

    [Fact]
    public async Task DpapiStoreFailsClosed()
    {
        var dir = TempDir();
        Directory.CreateDirectory(dir);
        File.WriteAllBytes(Path.Combine(dir, "session.dpapi"), new byte[48]);
        File.WriteAllBytes(Path.Combine(dir, "session.entropy"), new byte[32]);

        // Garbage blob or absent Hello key (or no DPAPI on this OS) → null, never a key or an exception.
        Assert.Null(await new DpapiSessionKeyStore(dir).LoadAsync("r"));

        var store = new DpapiSessionKeyStore(dir);
        if (!OperatingSystem.IsWindows())
            Assert.Throws<PlatformNotSupportedException>(() => store.Save(new byte[DpapiSessionKeyStore.KeyLength]));
        store.Delete();
        Assert.False(store.HasKey);
        Assert.False(File.Exists(Path.Combine(dir, "session.entropy")));
        Assert.Empty(Directory.GetFiles(dir));
    }

    [Fact]
    public void LinkedFilesAndDirectoriesAreRefused()
    {
        var dir = TempDir();
        Directory.CreateDirectory(dir);
        var target = TempDir() + "-target";
        Directory.CreateDirectory(target);
        var dirLink = Path.Combine(dir, "hello");
        Directory.CreateSymbolicLink(dirLink, target);
        Assert.Throws<UnauthorizedAccessException>(() => PrivateDirectory.Ensure(dirLink));

        var real = Path.Combine(dir, "real.bin");
        File.WriteAllBytes(real, new byte[8]);
        var fileLink = Path.Combine(dir, "session.dpapi");
        File.CreateSymbolicLink(fileLink, real);
        Assert.False(PrivateFile.Exists(fileLink));
        Assert.Throws<IOException>(() => PrivateFile.Write(fileLink, new byte[4]));
        Assert.Throws<IOException>(() => PrivateFile.Read(fileLink));
        PrivateFile.WipeAndDelete(fileLink); // unlinks only, never writes through
        Assert.False(File.Exists(fileLink));
        Assert.Equal(new byte[8], File.ReadAllBytes(real)); // the link target is untouched
        Assert.True(PrivateFile.Exists(real));
    }

    [Fact]
    public async Task HelloRefusedWhenLockedDuringPrompt()
    {
        var (t, c) = H.Make();
        t.Handler = (m, _) => m == "status" ? new JsonObject { ["vault_state"] = "locked" } : new JsonObject();
        var prefs = H.Prefs();
        prefs.RememberWithWindowsHello = true;
        var vm = new VaultViewModel(c, prefs, new LockDuringLoadStore(prefs));
        Assert.False(await vm.UnlockWithWindowsHelloAsync());
        Assert.DoesNotContain("unlock_session_key", t.Methods);
    }
}
