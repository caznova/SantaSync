using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Interop;

namespace SsyncWinApp.Media;

/// WPF element hosting the native child HWND that MFPlay renders video into.
/// Usage: player = new MfInMemoryMediaPlayer(host.VideoHwnd) after the host is loaded;
/// host.VideoInvalidated += (_, _) => player.UpdateVideo();
public sealed class MfVideoHost : HwndHost
{
    private const int WS_CHILD = 0x40000000, WS_VISIBLE = 0x10000000, WS_CLIPSIBLINGS = 0x04000000, WS_CLIPCHILDREN = 0x02000000;
    private const int WM_PAINT = 0x000F, WM_ERASEBKGND = 0x0014;

    public IntPtr VideoHwnd { get; private set; }
    /// Raised on WM_PAINT and resize; forward to MfInMemoryMediaPlayer.UpdateVideo().
    public event EventHandler? VideoInvalidated;

    protected override HandleRef BuildWindowCore(HandleRef hwndParent)
    {
        VideoHwnd = CreateWindowExW(0, "STATIC", "", WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            0, 0, 1, 1, hwndParent.Handle, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
        if (VideoHwnd == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error());
        return new HandleRef(this, VideoHwnd);
    }

    protected override void DestroyWindowCore(HandleRef hwnd)
    {
        DestroyWindow(hwnd.Handle);
        VideoHwnd = IntPtr.Zero;
    }

    protected override IntPtr WndProc(IntPtr hwnd, int msg, IntPtr wParam, IntPtr lParam, ref bool handled)
    {
        switch (msg)
        {
            case WM_ERASEBKGND:
                handled = true;
                return 1;
            case WM_PAINT:
                var ps = new PaintStruct();
                BeginPaint(hwnd, ref ps);
                VideoInvalidated?.Invoke(this, EventArgs.Empty);
                EndPaint(hwnd, ref ps);
                handled = true;
                return IntPtr.Zero;
        }
        return base.WndProc(hwnd, msg, wParam, lParam, ref handled);
    }

    protected override void OnRenderSizeChanged(SizeChangedInfo sizeInfo)
    {
        base.OnRenderSizeChanged(sizeInfo);
        VideoInvalidated?.Invoke(this, EventArgs.Empty);
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct PaintStruct
    {
        public IntPtr Hdc;
        public int Erase;
        public int Left, Top, Right, Bottom;
        public int Restore, IncUpdate;
        [MarshalAs(UnmanagedType.ByValArray, SizeConst = 32)] public byte[] Reserved;
    }

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true, ExactSpelling = true)]
    private static extern IntPtr CreateWindowExW(int exStyle, string className, string windowName, int style,
        int x, int y, int w, int h, IntPtr parent, IntPtr menu, IntPtr instance, IntPtr param);
    [DllImport("user32.dll", ExactSpelling = true)] private static extern bool DestroyWindow(IntPtr hwnd);
    [DllImport("user32.dll", ExactSpelling = true)] private static extern IntPtr BeginPaint(IntPtr hwnd, ref PaintStruct ps);
    [DllImport("user32.dll", ExactSpelling = true)] private static extern bool EndPaint(IntPtr hwnd, ref PaintStruct ps);
}
