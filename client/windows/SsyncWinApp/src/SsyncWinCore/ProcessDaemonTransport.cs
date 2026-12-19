using System.Diagnostics;
using System.Text;

namespace SsyncWinCore;

public sealed class ProcessDaemonTransport(string executablePath, string? stateDirectory = null) : IDaemonTransport
{
    private static readonly UTF8Encoding Utf8NoBom = new(false);
    private Process? _process;
    private readonly SemaphoreSlim _writeLock = new(1, 1);

    public event Action<ReadOnlyMemory<byte>>? LineReceived;
    public event Action<string>? Terminated;

    /// Debug: `$SSYNC_WIN_DAEMON`. Release: only the helper next to the app, refusing links that escape it.
    public static string? Locate()
    {
#if DEBUG
        var env = Environment.GetEnvironmentVariable("SSYNC_WIN_DAEMON");
        if (!string.IsNullOrEmpty(env) && File.Exists(env)) return Path.GetFullPath(env);
#endif
        return ResolveBundled(AppContext.BaseDirectory, "ssync-win-daemon.exe");
    }

    public static string? ResolveBundled(string baseDir, string fileName)
    {
        var root = Path.GetFullPath(baseDir);
        var candidate = Path.GetFullPath(Path.Combine(root, fileName));
        var info = new FileInfo(candidate);
        if (!info.Exists) return null;
        if (info.LinkTarget != null)
        {
            var target = info.ResolveLinkTarget(true)?.FullName;
            if (target == null || !IsInside(target, root)) return null;
            candidate = target;
        }
        return IsInside(candidate, root) ? candidate : null;
    }

    private static bool IsInside(string path, string root)
    {
        var r = Path.TrimEndingDirectorySeparator(root) + Path.DirectorySeparatorChar;
        return Path.GetFullPath(path).StartsWith(r, OperatingSystem.IsWindows() ? StringComparison.OrdinalIgnoreCase : StringComparison.Ordinal);
    }

    public Task StartAsync(CancellationToken ct = default)
    {
        var psi = new ProcessStartInfo(executablePath)
        {
            CreateNoWindow = true,
            UseShellExecute = false,
            RedirectStandardInput = true,
            RedirectStandardOutput = true,
            RedirectStandardError = false,
            StandardInputEncoding = Utf8NoBom,
            StandardOutputEncoding = Utf8NoBom,
        };
        if (stateDirectory != null)
        {
            psi.ArgumentList.Add("--state-dir");
            psi.ArgumentList.Add(stateDirectory);
        }
        var p = new Process { StartInfo = psi, EnableRaisingEvents = true };
        p.Exited += (_, _) => Terminated?.Invoke($"helper exited ({SafeExitCode(p)})");
        if (!p.Start()) throw new DaemonException(DaemonErrorCodes.Transport, "helper failed to start");
        _process = p;
        _ = Task.Run(async () =>
        {
            try
            {
                var stream = p.StandardOutput.BaseStream;
                var chunk = new byte[8192];
                var acc = new MemoryStream(256);
                int n;
                while ((n = await stream.ReadAsync(chunk)) > 0)
                {
                    var start = 0;
                    for (var i = 0; i < n; i++)
                    {
                        if (chunk[i] != (byte)'\n') continue;
                        acc.Write(chunk, start, i - start);
                        var line = acc.ToArray(); // a fresh zeroable buffer, never a string
                        acc.SetLength(0);
                        start = i + 1;
                        var len = line.Length > 0 && line[^1] == (byte)'\r' ? line.Length - 1 : line.Length;
                        if (len > 0) LineReceived?.Invoke(line.AsMemory(0, len));
                        Array.Clear(line); // dispatched; line bytes may carry key material
                    }
                    if (start < n) acc.Write(chunk, start, n - start);
                }
            }
            catch (Exception) { }
            Terminated?.Invoke("helper output closed");
        });
        return Task.CompletedTask;
    }

    private static string SafeExitCode(Process p)
    {
        try { return p.ExitCode.ToString(); } catch { return "?"; }
    }

    public async Task SendLineAsync(ReadOnlyMemory<byte> line, CancellationToken ct = default)
    {
        var p = _process ?? throw new DaemonException(DaemonErrorCodes.Transport, "helper not running");
        await _writeLock.WaitAsync(ct);
        try
        {
            var stdin = p.StandardInput.BaseStream;
            await stdin.WriteAsync(line, ct);
            await stdin.FlushAsync(ct);
        }
        finally { _writeLock.Release(); }
    }

    public async ValueTask DisposeAsync()
    {
        var p = _process;
        _process = null;
        if (p == null) return;
        try
        {
            p.StandardInput.Close();
            using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(5));
            await p.WaitForExitAsync(cts.Token);
        }
        catch
        {
            try { p.Kill(true); } catch { }
        }
        p.Dispose();
    }
}
