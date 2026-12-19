using System.Runtime.InteropServices;

namespace SsyncWinApp.Media;

/// Minimal Media Foundation / MFPlay surface used by the in-memory player. Raw vtable calls are used
/// where declaring the full COM interface would only add unused slots.
internal static unsafe class Mf
{
    public const int S_OK = 0;
    public const int E_NOTIMPL = unchecked((int)0x80004001);
    public const int E_POINTER = unchecked((int)0x80004003);
    public const int E_FAIL = unchecked((int)0x80004005);
    public const int E_INVALIDARG = unchecked((int)0x80070057);
    public const int MF_E_SHUTDOWN = unchecked((int)0xC00D3E85);
    public const int MF_VERSION = 0x00020070;
    public const uint MFBYTESTREAM_IS_READABLE = 0x1, MFBYTESTREAM_IS_SEEKABLE = 0x4, MFBYTESTREAM_DOES_NOT_USE_NETWORK = 0x800;
    public static readonly Guid IID_IMFAttributes = new("2cd2d921-c447-44a7-a13c-4adabfc247e3");
    public static readonly Guid MF_BYTESTREAM_CONTENT_TYPE = new("fc358289-3cb6-460c-a424-b6681260375a");

    [DllImport("mfplat.dll", ExactSpelling = true)] public static extern int MFStartup(int version, int flags);
    [DllImport("mfplat.dll", ExactSpelling = true)] public static extern int MFShutdown();
    [DllImport("mfplat.dll", ExactSpelling = true)] public static extern int MFCreateAttributes(out IntPtr attributes, uint initialSize);
    [DllImport("mfplat.dll", ExactSpelling = true)] public static extern int MFCreateAsyncResult(IntPtr obj, IntPtr callback, IntPtr state, out IntPtr result);
    [DllImport("mfplat.dll", ExactSpelling = true)] public static extern int MFInvokeCallback(IntPtr result);
    [DllImport("mfplay.dll", ExactSpelling = true)]
    public static extern int MFPCreateMediaPlayer([MarshalAs(UnmanagedType.LPWStr)] string? url, [MarshalAs(UnmanagedType.Bool)] bool startPlayback,
        int options, IMFPMediaPlayerCallback? callback, IntPtr hwnd, out IMFPMediaPlayer player);

    private static IntPtr Slot(IntPtr p, int i) => (*(IntPtr**)p)[i];
    public static int AsyncResultGetStatus(IntPtr r) => ((delegate* unmanaged[Stdcall]<IntPtr, int>)Slot(r, 4))(r);
    public static int AsyncResultSetStatus(IntPtr r, int hr) => ((delegate* unmanaged[Stdcall]<IntPtr, int, int>)Slot(r, 5))(r, hr);
    public static int AttributesSetString(IntPtr a, Guid key, string value)
    {
        fixed (char* s = value) return ((delegate* unmanaged[Stdcall]<IntPtr, Guid*, char*, int>)Slot(a, 25))(a, &key, s);
    }
    public static int MediaItemGetUserData(IntPtr item, out nint data)
    {
        nint d = 0;
        var hr = ((delegate* unmanaged[Stdcall]<IntPtr, nint*, int>)Slot(item, 6))(item, &d);
        data = d;
        return hr;
    }

    public static void Check(int hr)
    {
        if (hr < 0) Marshal.ThrowExceptionForHR(hr);
    }
}

[StructLayout(LayoutKind.Explicit, Size = 24)]
internal struct PropVariant
{
    [FieldOffset(0)] public ushort Vt;
    [FieldOffset(8)] public long Value;
    public static PropVariant I8(long v) => new() { Vt = 20, Value = v };
}

[StructLayout(LayoutKind.Sequential)]
internal struct MfpEventHeader
{
    public int EventType;
    public int HrEvent;
    public IntPtr MediaPlayer;
    public int State;
    public IntPtr PropertyStore;
}

[ComImport, Guid("ad4c1b00-4bf7-422f-9175-756693d9130d"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
internal unsafe interface IMFByteStream
{
    [PreserveSig] int GetCapabilities(out uint capabilities);
    [PreserveSig] int GetLength(out ulong length);
    [PreserveSig] int SetLength(ulong length);
    [PreserveSig] int GetCurrentPosition(out ulong position);
    [PreserveSig] int SetCurrentPosition(ulong position);
    [PreserveSig] int IsEndOfStream([MarshalAs(UnmanagedType.Bool)] out bool endOfStream);
    [PreserveSig] int Read(byte* pb, uint cb, out uint read);
    [PreserveSig] int BeginRead(byte* pb, uint cb, IntPtr callback, IntPtr state);
    [PreserveSig] int EndRead(IntPtr result, out uint read);
    [PreserveSig] int Write(byte* pb, uint cb, out uint written);
    [PreserveSig] int BeginWrite(byte* pb, uint cb, IntPtr callback, IntPtr state);
    [PreserveSig] int EndWrite(IntPtr result, out uint written);
    [PreserveSig] int Seek(int origin, long offset, uint flags, out ulong current);
    [PreserveSig] int Flush();
    [PreserveSig] int Close();
}

[ComImport, Guid("766C8FFB-5FDB-4fea-A28D-B912996F51BD"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
internal interface IMFPMediaPlayerCallback
{
    [PreserveSig] void OnMediaPlayerEvent(IntPtr header);
}

[ComImport, Guid("A714590A-58AF-430a-85BF-44F5EC838D85"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
internal interface IMFPMediaPlayer
{
    [PreserveSig] int Play();
    [PreserveSig] int Pause();
    [PreserveSig] int Stop();
    [PreserveSig] int FrameStep();
    [PreserveSig] int SetPosition(ref Guid positionType, ref PropVariant value);
    [PreserveSig] int GetPosition(ref Guid positionType, out PropVariant value);
    [PreserveSig] int GetDuration(ref Guid positionType, out PropVariant value);
    [PreserveSig] int SetRate(float rate);
    [PreserveSig] int GetRate(out float rate);
    [PreserveSig] int GetSupportedRates(int forward, out float slowest, out float fastest);
    [PreserveSig] int GetState(out int state);
    [PreserveSig] int CreateMediaItemFromURL(IntPtr url, int sync, nint userData, out IntPtr item);
    [PreserveSig] int CreateMediaItemFromObject([MarshalAs(UnmanagedType.IUnknown)] object obj, int sync, nint userData, out IntPtr item);
    [PreserveSig] int SetMediaItem(IntPtr item);
    [PreserveSig] int ClearMediaItem();
    [PreserveSig] int GetMediaItem(out IntPtr item);
    [PreserveSig] int GetVolume(out float volume);
    [PreserveSig] int SetVolume(float volume);
    [PreserveSig] int GetBalance(out float balance);
    [PreserveSig] int SetBalance(float balance);
    [PreserveSig] int GetMute(out int mute);
    [PreserveSig] int SetMute(int mute);
    [PreserveSig] int GetNativeVideoSize(IntPtr video, IntPtr arVideo);
    [PreserveSig] int GetIdealVideoSize(IntPtr min, IntPtr max);
    [PreserveSig] int SetVideoSourceRect(IntPtr rect);
    [PreserveSig] int GetVideoSourceRect(IntPtr rect);
    [PreserveSig] int SetAspectRatioMode(uint mode);
    [PreserveSig] int GetAspectRatioMode(out uint mode);
    [PreserveSig] int GetVideoWindow(out IntPtr hwnd);
    [PreserveSig] int UpdateVideo();
    [PreserveSig] int SetBorderColor(uint color);
    [PreserveSig] int GetBorderColor(out uint color);
    [PreserveSig] int InsertEffect(IntPtr effect, int optional);
    [PreserveSig] int RemoveEffect(IntPtr effect);
    [PreserveSig] int RemoveAllEffects();
    [PreserveSig] int Shutdown();
}
