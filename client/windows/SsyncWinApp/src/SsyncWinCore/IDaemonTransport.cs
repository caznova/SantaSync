namespace SsyncWinCore;

/// A line-oriented duplex pipe to the helper. Lines are NDJSON without the trailing newline.
public interface IDaemonTransport : IAsyncDisposable
{
    /// Line bytes without the newline, valid only during the invocation: handlers must copy whatever they keep.
    event Action<ReadOnlyMemory<byte>>? LineReceived;
    event Action<string>? Terminated;
    Task StartAsync(CancellationToken ct = default);
    /// `line` includes its trailing newline; secret-bearing lines are wiped by their sender after the write.
    Task SendLineAsync(ReadOnlyMemory<byte> line, CancellationToken ct = default);
}
