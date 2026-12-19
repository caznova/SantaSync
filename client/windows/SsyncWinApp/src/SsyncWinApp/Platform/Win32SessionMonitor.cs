using System.Runtime.InteropServices;
using System.Windows.Interop;
using System.Windows.Threading;
using SsyncWinCore;

namespace SsyncWinApp.Platform;

/// Hidden message window feeding session lock, suspend and idle signals to AutoLockController.
public sealed class Win32SessionMonitor : IDisposable
{
    private const int WM_WTSSESSION_CHANGE = 0x02B1, WTS_CONSOLE_DISCONNECT = 0x2, WTS_REMOTE_DISCONNECT = 0x4, WTS_SESSION_LOGOFF = 0x6, WTS_SESSION_LOCK = 0x7;
    private const int WM_POWERBROADCAST = 0x0218, PBT_APMSUSPEND = 0x4, WM_QUERYENDSESSION = 0x0011, WM_ENDSESSION = 0x0016;
    private const int NOTIFY_FOR_THIS_SESSION = 0;
    private readonly HwndSource _source;
    private readonly DispatcherTimer _idleTimer;
    private readonly AutoLockController _controller;

    [DllImport("wtsapi32.dll", SetLastError = true)] private static extern bool WTSRegisterSessionNotification(IntPtr hwnd, int flags);
    [DllImport("wtsapi32.dll")] private static extern bool WTSUnRegisterSessionNotification(IntPtr hwnd);
    [DllImport("user32.dll")] private static extern bool GetLastInputInfo(ref LASTINPUTINFO info);

    [StructLayout(LayoutKind.Sequential)]
    private struct LASTINPUTINFO { public uint cbSize; public uint dwTime; }

    public Win32SessionMonitor(AutoLockController controller)
    {
        _controller = controller;
        _source = new HwndSource(new HwndSourceParameters("SsyncSessionMonitor") { Width = 0, Height = 0, WindowStyle = 0 });
        _source.AddHook(Hook);
        // Without session notifications a screen lock would go unseen; that is reported, idle/sleep still apply.
        SessionNotificationsActive = WTSRegisterSessionNotification(_source.Handle, NOTIFY_FOR_THIS_SESSION);
        _idleTimer = new DispatcherTimer { Interval = TimeSpan.FromSeconds(15) };
        _idleTimer.Tick += (_, _) => _controller.OnIdle(IdleTime());
        _idleTimer.Start();
    }

    public bool SessionNotificationsActive { get; }

    public static TimeSpan IdleTime()
    {
        var info = new LASTINPUTINFO { cbSize = (uint)Marshal.SizeOf<LASTINPUTINFO>() };
        return GetLastInputInfo(ref info) ? TimeSpan.FromMilliseconds(unchecked((uint)Environment.TickCount - info.dwTime)) : TimeSpan.Zero;
    }

    private IntPtr Hook(IntPtr hwnd, int msg, IntPtr wParam, IntPtr lParam, ref bool handled)
    {
        var w = wParam.ToInt64();
        if (msg == WM_WTSSESSION_CHANGE && w is WTS_SESSION_LOCK or WTS_CONSOLE_DISCONNECT or WTS_REMOTE_DISCONNECT) _controller.OnScreenLock();
        else if (msg == WM_WTSSESSION_CHANGE && w == WTS_SESSION_LOGOFF) _controller.OnExit();
        else if (msg == WM_POWERBROADCAST && w == PBT_APMSUSPEND) _controller.OnSleep();
        else if (msg == WM_QUERYENDSESSION || (msg == WM_ENDSESSION && w != 0)) _controller.OnExit();
        return IntPtr.Zero;
    }

    public void Dispose()
    {
        _idleTimer.Stop();
        WTSUnRegisterSessionNotification(_source.Handle);
        _source.RemoveHook(Hook);
        _source.Dispose();
    }
}
