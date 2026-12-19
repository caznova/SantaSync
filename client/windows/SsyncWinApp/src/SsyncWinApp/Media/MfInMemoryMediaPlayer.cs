using System.IO;
using System.Runtime.InteropServices;
using System.Runtime.Versioning;

namespace SsyncWinApp.Media;

public enum MfPlaybackState { Closed, Opening, Ready, Playing, Paused, Stopped, Ended, Failed }

/// Audio/video playback of a vault file straight from a seekable in-memory source (VaultRangeStream) via
/// Media Foundation (MFPlay) and an IMFByteStream adapter. No temp file, URL, or loopback server.
/// Video renders into a native child HWND (see MfVideoHost); pass IntPtr.Zero for audio only.
/// Thread affinity: create and call on one STA thread with a message loop (the WPF UI thread); MFPlay
/// delivers events on that thread. Every Open/Close bumps Generation; events and reads of an older
/// generation are dropped, and its source is disposed (zeroed) as soon as no read is in flight.
[SupportedOSPlatform("windows")]
public sealed class MfInMemoryMediaPlayer : IDisposable
{
    private const int EvPlay = 0, EvPause = 1, EvStop = 2, EvMediaItemSet = 6, EvError = 10, EvPlaybackEnded = 11;
    private readonly IntPtr _videoHwnd;
    private readonly int _thread = Environment.CurrentManagedThreadId;
    private IMFPMediaPlayer? _player;
    private MfByteStream? _stream;
    private Callback? _callback;
    private bool _autoPlay;
    private bool _disposed;

    public MfInMemoryMediaPlayer(IntPtr videoHwnd)
    {
        _videoHwnd = videoHwnd;
        Mf.Check(Mf.MFStartup(Mf.MF_VERSION, 0));
    }

    public long Generation { get; private set; }
    public MfPlaybackState State { get; private set; }
    /// (generation, state, HRESULT of the event). Raised on the owner thread, never for stale generations.
    public event Action<long, MfPlaybackState, int>? StateChanged;

    /// Takes ownership of `source` (disposed on Close/next Open/Dispose or on failure).
    /// `contentType` is the MIME type from vault metadata (e.g. "video/mp4"); it replaces URL/extension sniffing.
    public long Open(Stream source, string contentType, bool autoPlay = true)
    {
        ArgumentNullException.ThrowIfNull(source);
        try
        {
            EnsureUsable();
            ArgumentException.ThrowIfNullOrEmpty(contentType);
            CloseCurrent();
        }
        catch
        {
            source.Dispose();
            throw;
        }
        var gen = Generation;
        var stream = new MfByteStream(source, gen, contentType);
        var item = IntPtr.Zero;
        try
        {
            _stream = stream;
            _callback = new Callback(this, gen);
            _autoPlay = autoPlay;
            Mf.Check(Mf.MFPCreateMediaPlayer(null, false, 0, _callback, _videoHwnd, out var player));
            _player = player;
            Mf.Check(player.CreateMediaItemFromObject(stream, 1, (nint)gen, out item));
            Mf.Check(player.SetMediaItem(item));
            Set(MfPlaybackState.Opening, 0);
            return gen;
        }
        catch
        {
            CloseCurrent();
            stream.Shutdown();
            throw;
        }
        finally
        {
            if (item != IntPtr.Zero) Marshal.Release(item);
        }
    }

    public void Play() => Mf.Check(Active().Play());
    public void Pause() => Mf.Check(Active().Pause());
    public void Stop() => Mf.Check(Active().Stop());

    public void Seek(TimeSpan position)
    {
        ArgumentOutOfRangeException.ThrowIfLessThan(position, TimeSpan.Zero);
        var type = Guid.Empty; // MFP_POSITIONTYPE_100NS
        var value = PropVariant.I8(position.Ticks);
        Mf.Check(Active().SetPosition(ref type, ref value));
    }

    public TimeSpan? Position => Time(static (IMFPMediaPlayer p, ref Guid g, out PropVariant v) => p.GetPosition(ref g, out v));
    public TimeSpan? Duration => Time(static (IMFPMediaPlayer p, ref Guid g, out PropVariant v) => p.GetDuration(ref g, out v));

    public float Volume
    {
        get { Mf.Check(Active().GetVolume(out var v)); return v; }
        set => Mf.Check(Active().SetVolume(Math.Clamp(value, 0f, 1f)));
    }

    /// Call from the video HWND's WM_PAINT and on resize.
    public void UpdateVideo()
    {
        EnsureUsable();
        if (_player is not null && _videoHwnd != IntPtr.Zero) _player.UpdateVideo();
    }

    /// Stops playback, invalidates the generation and wipes the source. Safe to call repeatedly (e.g. on lock).
    public void Close()
    {
        EnsureUsable();
        CloseCurrent();
        State = MfPlaybackState.Closed;
    }

    public void Dispose()
    {
        if (_disposed) return;
        if (Environment.CurrentManagedThreadId != _thread) throw new InvalidOperationException("dispose on the owner thread");
        CloseCurrent();
        _disposed = true;
        Mf.MFShutdown();
    }

    private delegate int TimeGetter(IMFPMediaPlayer p, ref Guid type, out PropVariant value);

    private TimeSpan? Time(TimeGetter get)
    {
        var type = Guid.Empty;
        return get(Active(), ref type, out var v) >= 0 && v.Vt is 20 or 21 ? TimeSpan.FromTicks(v.Value) : null;
    }

    private IMFPMediaPlayer Active()
    {
        EnsureUsable();
        return _player ?? throw new InvalidOperationException("no media open");
    }

    private void EnsureUsable()
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        if (Environment.CurrentManagedThreadId != _thread) throw new InvalidOperationException("MfInMemoryMediaPlayer is thread-affine");
    }

    private void CloseCurrent()
    {
        Generation++;
        var player = _player;
        var stream = _stream;
        _player = null;
        _stream = null;
        _callback = null;
        if (player is not null)
        {
            player.Shutdown();
            Marshal.FinalReleaseComObject(player);
        }
        stream?.Shutdown();
    }

    private void Set(MfPlaybackState state, int hr)
    {
        State = state;
        StateChanged?.Invoke(Generation, state, hr);
    }

    private unsafe void OnEvent(long gen, MfpEventHeader* h)
    {
        if (_disposed || gen != Generation || _player is null) return;
        if (h->HrEvent < 0 || h->EventType == EvError)
        {
            Set(MfPlaybackState.Failed, h->HrEvent);
            return;
        }
        switch (h->EventType)
        {
            case EvMediaItemSet:
                // MFP_MEDIAITEM_SET_EVENT: header followed by IMFPMediaItem*.
                var item = *(IntPtr*)((byte*)h + sizeof(MfpEventHeader));
                if (item == IntPtr.Zero || Mf.MediaItemGetUserData(item, out var data) < 0 || data != (nint)gen) return;
                Set(MfPlaybackState.Ready, 0);
                if (_autoPlay) Mf.Check(_player.Play());
                break;
            case EvPlay: Set(MfPlaybackState.Playing, 0); break;
            case EvPause: Set(MfPlaybackState.Paused, 0); break;
            case EvStop: Set(MfPlaybackState.Stopped, 0); break;
            case EvPlaybackEnded: Set(MfPlaybackState.Ended, 0); break;
        }
    }

    [ComVisible(true), ClassInterface(ClassInterfaceType.None)]
    private sealed class Callback : IMFPMediaPlayerCallback
    {
        private readonly WeakReference<MfInMemoryMediaPlayer> _owner;
        private readonly long _gen;
        public Callback(MfInMemoryMediaPlayer owner, long gen) { _owner = new(owner); _gen = gen; }

        public unsafe void OnMediaPlayerEvent(IntPtr header)
        {
            if (header == IntPtr.Zero || !_owner.TryGetTarget(out var owner)) return;
            if (Environment.CurrentManagedThreadId != owner._thread) return;
            try { owner.OnEvent(_gen, (MfpEventHeader*)header); }
            catch (Exception e) { owner.Set(MfPlaybackState.Failed, e.HResult); }
        }
    }
}
