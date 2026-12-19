using System.IO;
using System.Buffers;
using System.Collections.Concurrent;
using System.Runtime.InteropServices;

namespace SsyncWinApp.Media;

/// IMFByteStream over a seekable plaintext source (VaultRangeStream). Bytes are copied straight from the
/// source's bounded window into the Media Foundation buffer: no managed copy, no disk, no URL.
/// Owns the source: Close/Shutdown disposes it (VaultRangeStream zeroes its chunks) once no read is in
/// flight. After shutdown every call fails with MF_E_SHUTDOWN, so stale-generation reads never see data.
[ComVisible(true), ClassInterface(ClassInterfaceType.None)]
internal sealed class MfByteStream : IMFByteStream, ICustomQueryInterface
{
    private readonly Stream _source;
    private readonly long _length;
    private readonly SemaphoreSlim _gate = new(1, 1);
    private readonly CancellationTokenSource _cts = new();
    private readonly ConcurrentDictionary<IntPtr, uint> _completed = new();
    private readonly object _lock = new();
    private IntPtr _attributes;
    private int _inflight;
    private bool _closed;
    private long _position;

    public MfByteStream(Stream source, long generation, string? contentType)
    {
        ArgumentNullException.ThrowIfNull(source);
        if (!source.CanRead || !source.CanSeek) throw new ArgumentException("source must be readable and seekable", nameof(source));
        _source = source;
        _length = source.Length;
        Generation = generation;
        if (contentType is null) return;
        Mf.Check(Mf.MFCreateAttributes(out _attributes, 1));
        Mf.Check(Mf.AttributesSetString(_attributes, Mf.MF_BYTESTREAM_CONTENT_TYPE, contentType));
    }

    public long Generation { get; }
    public bool IsShutdown { get { lock (_lock) return _closed; } }

    /// Invalidates the stream; the source is disposed now or when the last in-flight read ends.
    public void Shutdown()
    {
        bool release;
        lock (_lock)
        {
            if (_closed) return;
            _closed = true;
            release = _inflight == 0;
        }
        _cts.Cancel();
        if (release) ReleaseResources();
    }

    private bool Enter()
    {
        lock (_lock)
        {
            if (_closed) return false;
            _inflight++;
            return true;
        }
    }

    private void Exit()
    {
        bool release;
        lock (_lock) release = --_inflight == 0 && _closed;
        if (release) ReleaseResources();
    }

    private void ReleaseResources()
    {
        _source.Dispose();
        var a = Interlocked.Exchange(ref _attributes, IntPtr.Zero);
        if (a != IntPtr.Zero) Marshal.Release(a);
    }

    public int GetCapabilities(out uint capabilities)
    {
        capabilities = Mf.MFBYTESTREAM_IS_READABLE | Mf.MFBYTESTREAM_IS_SEEKABLE | Mf.MFBYTESTREAM_DOES_NOT_USE_NETWORK;
        return IsShutdown ? Mf.MF_E_SHUTDOWN : Mf.S_OK;
    }

    public int GetLength(out ulong length)
    {
        length = (ulong)_length;
        return IsShutdown ? Mf.MF_E_SHUTDOWN : Mf.S_OK;
    }

    public int SetLength(ulong length) => Mf.E_NOTIMPL;

    public int GetCurrentPosition(out ulong position)
    {
        position = (ulong)Interlocked.Read(ref _position);
        return IsShutdown ? Mf.MF_E_SHUTDOWN : Mf.S_OK;
    }

    public int SetCurrentPosition(ulong position)
    {
        if (IsShutdown) return Mf.MF_E_SHUTDOWN;
        if (position > long.MaxValue) return Mf.E_INVALIDARG;
        Interlocked.Exchange(ref _position, (long)position);
        return Mf.S_OK;
    }

    public int IsEndOfStream(out bool endOfStream)
    {
        endOfStream = Interlocked.Read(ref _position) >= _length;
        return IsShutdown ? Mf.MF_E_SHUTDOWN : Mf.S_OK;
    }

    public unsafe int Read(byte* pb, uint cb, out uint read)
    {
        read = 0;
        if (pb == null && cb != 0) return Mf.E_POINTER;
        if (!Enter()) return Mf.MF_E_SHUTDOWN;
        try
        {
            _gate.Wait(_cts.Token);
            try
            {
                var pos = Interlocked.Read(ref _position);
                var dst = new Span<byte>(pb, (int)Math.Min(cb, int.MaxValue));
                _source.Position = pos;
                var total = 0;
                while (total < dst.Length)
                {
                    var n = _source.Read(dst[total..]);
                    if (n == 0) break;
                    total += n;
                }
                Interlocked.Exchange(ref _position, pos + total);
                read = (uint)total;
                return Mf.S_OK;
            }
            finally { _gate.Release(); }
        }
        catch (Exception e) { return ToHr(e); }
        finally { Exit(); }
    }

    public unsafe int BeginRead(byte* pb, uint cb, IntPtr callback, IntPtr state)
    {
        if ((pb == null && cb != 0) || callback == IntPtr.Zero) return Mf.E_POINTER;
        if (!Enter()) return Mf.MF_E_SHUTDOWN;
        var hr = Mf.MFCreateAsyncResult(IntPtr.Zero, callback, state, out var result);
        if (hr < 0)
        {
            Exit();
            return hr;
        }
        var buffer = new NativeBuffer(pb, (int)Math.Min(cb, int.MaxValue));
        var pos = Interlocked.Read(ref _position);
        _ = Task.Run(() => CompleteReadAsync(result, pos, buffer));
        return Mf.S_OK;
    }

    private async Task CompleteReadAsync(IntPtr result, long pos, NativeBuffer buffer)
    {
        var hr = Mf.S_OK;
        var total = 0;
        try
        {
            await _gate.WaitAsync(_cts.Token).ConfigureAwait(false);
            try
            {
                _source.Position = pos;
                var dst = buffer.Memory;
                while (total < dst.Length)
                {
                    var n = await _source.ReadAsync(dst[total..], _cts.Token).ConfigureAwait(false);
                    if (n == 0) break;
                    total += n;
                }
                Interlocked.Exchange(ref _position, pos + total);
            }
            finally { _gate.Release(); }
        }
        catch (Exception e) { hr = ToHr(e); total = 0; }
        finally { Exit(); }
        _completed[result] = (uint)total;
        Mf.AsyncResultSetStatus(result, hr);
        Mf.MFInvokeCallback(result);
        Marshal.Release(result);
    }

    public int EndRead(IntPtr result, out uint read)
    {
        read = 0;
        if (result == IntPtr.Zero) return Mf.E_POINTER;
        if (_completed.TryRemove(result, out var n)) read = n;
        return Mf.AsyncResultGetStatus(result);
    }

    public unsafe int Write(byte* pb, uint cb, out uint written) { written = 0; return Mf.E_NOTIMPL; }
    public unsafe int BeginWrite(byte* pb, uint cb, IntPtr callback, IntPtr state) => Mf.E_NOTIMPL;
    public int EndWrite(IntPtr result, out uint written) { written = 0; return Mf.E_NOTIMPL; }

    public int Seek(int origin, long offset, uint flags, out ulong current)
    {
        current = (ulong)Interlocked.Read(ref _position);
        if (IsShutdown) return Mf.MF_E_SHUTDOWN;
        if (origin is not (0 or 1)) return Mf.E_INVALIDARG;
        var p = (origin == 0 ? 0 : (long)current) + offset;
        if (p < 0) return Mf.E_INVALIDARG;
        Interlocked.Exchange(ref _position, p);
        current = (ulong)p;
        return Mf.S_OK;
    }

    public int Flush() => IsShutdown ? Mf.MF_E_SHUTDOWN : Mf.S_OK;

    public int Close()
    {
        Shutdown();
        return Mf.S_OK;
    }

    /// Answers IMFAttributes (MF_BYTESTREAM_CONTENT_TYPE) so the source resolver needs no URL or extension.
    /// ponytail: QI back to IUnknown from the returned store is the store's identity, not ours; MF only reads it.
    public CustomQueryInterfaceResult GetInterface(ref Guid iid, out IntPtr ppv)
    {
        ppv = IntPtr.Zero;
        if (iid != Mf.IID_IMFAttributes) return CustomQueryInterfaceResult.NotHandled;
        lock (_lock)
        {
            if (_closed || _attributes == IntPtr.Zero) return CustomQueryInterfaceResult.Failed;
            return Marshal.QueryInterface(_attributes, in iid, out ppv) >= 0 ? CustomQueryInterfaceResult.Handled : CustomQueryInterfaceResult.Failed;
        }
    }

    private static int ToHr(Exception e) => e switch
    {
        OperationCanceledException or ObjectDisposedException => Mf.MF_E_SHUTDOWN,
        _ => e.HResult < 0 && e is COMException ? e.HResult : Mf.E_FAIL,
    };

    /// Memory<byte> view of the MF-owned buffer; valid until the read completes (MF keeps it alive until EndRead).
    private sealed unsafe class NativeBuffer : MemoryManager<byte>
    {
        private readonly byte* _p;
        private readonly int _len;
        public NativeBuffer(byte* p, int len) { _p = p; _len = len; }
        public override Span<byte> GetSpan() => new(_p, _len);
        public override MemoryHandle Pin(int elementIndex = 0) => new(_p + elementIndex);
        public override void Unpin() { }
        protected override void Dispose(bool disposing) { }
    }
}
