using System.Security.Cryptography;

namespace SsyncWinCore;

/// Seekable read-only stream over `read_file_range`. Plaintext lives only in a bounded window of
/// in-memory chunks (default 2 x 1 MiB) that is zeroed on eviction, Wipe() and Dispose. Never touches disk.
public sealed class VaultRangeStream : Stream
{
    public const int DefaultChunkSize = 1 << 20;
    private readonly Func<ulong, uint, CancellationToken, Task<FileRangeResult>> _read;
    private readonly int _chunkSize;
    private readonly int _maxChunks;
    private readonly LinkedList<(long Index, byte[] Data, int Length)> _chunks = new();
    private long _position;
    private bool _disposed;

    public VaultRangeStream(DaemonClient client, string nodeId, long length, int chunkSize = DefaultChunkSize, int maxChunks = 2)
        : this((o, l, ct) => client.ReadFileRangeAsync(nodeId, o, l, ct), length, chunkSize, maxChunks) { }

    public VaultRangeStream(Func<ulong, uint, CancellationToken, Task<FileRangeResult>> read, long length, int chunkSize = DefaultChunkSize, int maxChunks = 2)
    {
        ArgumentOutOfRangeException.ThrowIfNegative(length);
        ArgumentOutOfRangeException.ThrowIfLessThan(chunkSize, 1);
        ArgumentOutOfRangeException.ThrowIfLessThan(maxChunks, 1);
        _read = read;
        Length = length;
        _chunkSize = chunkSize;
        _maxChunks = maxChunks;
    }

    public override bool CanRead => !_disposed;
    public override bool CanSeek => !_disposed;
    public override bool CanWrite => false;
    public override long Length { get; }
    public int CachedChunkCount => _chunks.Count;

    public override long Position
    {
        get => _position;
        set => Seek(value, SeekOrigin.Begin);
    }

    public override long Seek(long offset, SeekOrigin origin)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        var p = origin switch { SeekOrigin.Begin => offset, SeekOrigin.Current => _position + offset, _ => Length + offset };
        if (p < 0) throw new IOException("seek before start");
        return _position = p;
    }

    public override int Read(byte[] buffer, int offset, int count) => Read(buffer.AsSpan(offset, count));

    public override int Read(Span<byte> buffer)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        var chunk = GetChunkSync(_position / _chunkSize);
        return CopyOut(chunk, buffer);
    }

    public override async ValueTask<int> ReadAsync(Memory<byte> buffer, CancellationToken ct = default)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        if (_position >= Length || buffer.Length == 0) return 0;
        var idx = _position / _chunkSize;
        var chunk = Find(idx) ?? await FetchAsync(idx, ct);
        return CopyOut(chunk, buffer.Span);
    }

    public override Task<int> ReadAsync(byte[] buffer, int offset, int count, CancellationToken ct) => ReadAsync(buffer.AsMemory(offset, count), ct).AsTask();

    private (long Index, byte[] Data, int Length)? GetChunkSync(long idx)
    {
        if (_position >= Length) return null;
        return Find(idx) ?? FetchAsync(idx, CancellationToken.None).GetAwaiter().GetResult();
    }

    private int CopyOut((long Index, byte[] Data, int Length)? chunk, Span<byte> dest)
    {
        if (chunk is not { } c || _position >= Length) return 0;
        var within = (int)(_position - c.Index * _chunkSize);
        var n = Math.Min(dest.Length, c.Length - within);
        if (n <= 0) return 0;
        c.Data.AsSpan(within, n).CopyTo(dest);
        _position += n;
        return n;
    }

    private (long Index, byte[] Data, int Length)? Find(long idx)
    {
        for (var n = _chunks.First; n != null; n = n.Next)
            if (n.Value.Index == idx)
            {
                _chunks.Remove(n);
                _chunks.AddFirst(n);
                return n.Value;
            }
        return null;
    }

    private async Task<(long Index, byte[] Data, int Length)> FetchAsync(long idx, CancellationToken ct)
    {
        var start = idx * _chunkSize;
        var want = (uint)Math.Min(_chunkSize, Length - start);
        var r = await _read((ulong)start, want, ct);
        ObjectDisposedException.ThrowIf(_disposed, this);
        var buf = new byte[_chunkSize];
        byte[] decoded = Convert.FromBase64String(r.DataB64);
        var len = Math.Min(decoded.Length, _chunkSize);
        decoded.AsSpan(0, len).CopyTo(buf);
        CryptographicOperations.ZeroMemory(decoded);
        var entry = (idx, buf, len);
        _chunks.AddFirst(entry);
        while (_chunks.Count > _maxChunks)
        {
            CryptographicOperations.ZeroMemory(_chunks.Last!.Value.Data);
            _chunks.RemoveLast();
        }
        return entry;
    }

    /// Zeroes every cached chunk (on lock) without closing the stream.
    public void Wipe()
    {
        foreach (var c in _chunks) CryptographicOperations.ZeroMemory(c.Data);
        _chunks.Clear();
    }

    /// Test hook: true when every buffer ever held is no longer referenced with plaintext.
    internal IEnumerable<byte[]> DebugBuffers => _chunks.Select(c => c.Data);

    protected override void Dispose(bool disposing)
    {
        if (!_disposed)
        {
            Wipe();
            _disposed = true;
        }
        base.Dispose(disposing);
    }

    public override void Flush() { }
    public override void SetLength(long value) => throw new NotSupportedException();
    public override void Write(byte[] buffer, int offset, int count) => throw new NotSupportedException();
}
