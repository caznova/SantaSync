using SsyncWinApp.Media;

namespace SsyncWinApp.Media.Tests;

public class MfByteStreamTests
{
    /// Plaintext source like VaultRangeStream: short reads, zeroes its buffer on Dispose, optional blocking read.
    private sealed class WipingStream(byte[] data, int maxRead = 3) : MemoryStream(data, writable: false)
    {
        public readonly byte[] Data = data;
        public ManualResetEventSlim? Gate;
        public readonly ManualResetEventSlim InRead = new();
        public bool Disposed;
        public override int Read(Span<byte> buffer)
        {
            InRead.Set();
            Gate?.Wait();
            return base.Read(buffer[..Math.Min(buffer.Length, maxRead)]);
        }
        protected override void Dispose(bool disposing)
        {
            Array.Clear(Data);
            Disposed = true;
            base.Dispose(disposing);
        }
    }

    private static unsafe int ReadInto(IMFByteStream s, byte[] buf)
    {
        fixed (byte* p = buf) return s.Read(p, (uint)buf.Length, out _);
    }

    private static byte[] Bytes(int n) => Enumerable.Range(1, n).Select(i => (byte)i).ToArray();

    [Fact]
    public unsafe void ReadsFullRequestsAcrossShortSourceReadsAndSeeks()
    {
        var src = new WipingStream(Bytes(10));
        IMFByteStream s = new MfByteStream(src, 1, null);
        Assert.Equal(0, s.GetLength(out var len));
        Assert.Equal(10UL, len);
        Assert.Equal(0, s.GetCapabilities(out var caps));
        Assert.Equal(0x805u, caps);

        var buf = new byte[8];
        fixed (byte* p = buf)
        {
            Assert.Equal(0, s.Read(p, 8, out var n));
            Assert.Equal(8u, n);
            Assert.Equal(Bytes(8), buf);
            Assert.Equal(0, s.Seek(1, -2, 0, out var cur));
            Assert.Equal(6UL, cur);
            Assert.Equal(0, s.Read(p, 8, out n));
            Assert.Equal(4u, n);
            Assert.Equal(new byte[] { 7, 8, 9, 10 }, buf[..4]);
            Assert.Equal(0, s.IsEndOfStream(out var eos));
            Assert.True(eos);
            Assert.Equal(Mf.E_INVALIDARG, s.Seek(0, -1, 0, out _));
            Assert.Equal(0, s.SetCurrentPosition(3));
            Assert.Equal(0, s.Read(p, 1, out n));
            Assert.Equal(4, buf[0]);
        }
        Assert.Equal(Mf.E_NOTIMPL, s.Write(null, 0, out _));
    }

    [Fact]
    public unsafe void CloseWipesSourceAndRejectsStaleCalls()
    {
        var src = new WipingStream(Bytes(10));
        IMFByteStream s = new MfByteStream(src, 7, null);
        Assert.Equal(0, s.Close());
        Assert.True(src.Disposed);
        Assert.All(src.Data, b => Assert.Equal(0, b));
        var buf = new byte[4];
        fixed (byte* p = buf)
        {
            Assert.Equal(Mf.MF_E_SHUTDOWN, s.Read(p, 4, out var n));
            Assert.Equal(0u, n);
        }
        Assert.Equal(new byte[4], buf);
        Assert.Equal(Mf.MF_E_SHUTDOWN, s.GetLength(out _));
        Assert.Equal(Mf.MF_E_SHUTDOWN, s.SetCurrentPosition(0));
        Assert.Equal(0, s.Close());
    }

    [Fact]
    public async Task ShutdownDuringReadDefersWipeUntilReadReturns()
    {
        var src = new WipingStream(Bytes(10), maxRead: 10) { Gate = new ManualResetEventSlim() };
        var s = new MfByteStream(src, 2, null);
        var buf = new byte[4];
        var read = Task.Run(() => ReadInto(s, buf));
        Assert.True(src.InRead.Wait(5000));
        s.Shutdown();
        Assert.False(src.Disposed);
        src.Gate.Set();
        Assert.Equal(0, await read);
        Assert.True(src.Disposed);
        Assert.All(src.Data, b => Assert.Equal(0, b));
    }

    [Fact]
    public void RejectsNonSeekableSource()
    {
        var pipe = new System.IO.Pipes.AnonymousPipeServerStream();
        Assert.Throws<ArgumentException>(() => new MfByteStream(pipe, 1, null));
        pipe.Dispose();
    }
}
