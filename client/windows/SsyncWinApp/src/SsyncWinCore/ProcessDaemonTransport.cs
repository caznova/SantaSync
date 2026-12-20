using System.Diagnostics;
using System.Security.Cryptography;
using System.Text;

namespace SsyncWinCore;

/// Growable NDJSON line accumulator that deterministically zeroes old arrays on resize,
/// consumed line slices after dispatch, and its backing storage on disposal.
internal sealed class ZeroingLineBuffer(int initialCapacity = 1024) : IDisposable
{
    private byte[] _buffer = new byte[Math.Max(64, initialCapacity)];
    private int _length;

    public byte[] DebugBackingBuffer => _buffer;

    public void Feed(ReadOnlySpan<byte> chunk, Action<ReadOnlyMemory<byte>> onLine)
    {
        var start = 0;
        for (var i = 0; i < chunk.Length; i++)
        {
            if (chunk[i] != (byte)'\n') continue;
            Append(chunk[start..i]);
            start = i + 1;
            var lineLen = _length > 0 && _buffer[_length - 1] == (byte)'\r' ? _length - 1 : _length;
            try
            {
                if (lineLen > 0) onLine(_buffer.AsMemory(0, lineLen));
            }
            finally
            {
                CryptographicOperations.ZeroMemory(_buffer.AsSpan(0, _length));
                _length = 0;
            }
        }
        if (start < chunk.Length) Append(chunk[start..]);
    }

    private void Append(ReadOnlySpan<byte> data)
    {
        if (data.IsEmpty) return;
        var needed = checked(_length + data.Length);
        if (needed > _buffer.Length)
        {
            var nextCap = _buffer.Length;
            while (nextCap < needed) nextCap = checked(nextCap * 2);
            var next = new byte[nextCap];
            _buffer.AsSpan(0, _length).CopyTo(next);
            CryptographicOperations.ZeroMemory(_buffer);
            _buffer = next;
        }
        data.CopyTo(_buffer.AsSpan(_length));
        _length = needed;
    }

    public void Dispose()
    {
        CryptographicOperations.ZeroMemory(_buffer);
        _length = 0;
    }
}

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
            var chunk = new byte[8192];
            using var acc = new ZeroingLineBuffer(1024);
            try
            {
                var stream = p.StandardOutput.BaseStream;
                int n;
                while ((n = await stream.ReadAsync(chunk)) > 0)
                {
                    acc.Feed(chunk.AsSpan(0, n), line => LineReceived?.Invoke(line));
                    CryptographicOperations.ZeroMemory(chunk.AsSpan(0, n));
                }
            }
            catch (Exception) { }
            finally
            {
                CryptographicOperations.ZeroMemory(chunk);
            }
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
