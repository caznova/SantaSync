using System.Runtime.InteropServices;
using System.Windows.Interop;

namespace SsyncWinApp.Platform;

/// Shell_NotifyIconW tray icon with a native popup menu; no WinForms.
public sealed class TrayIconManager : IDisposable
{
    private const int WM_APP_TRAY = 0x8001, WM_LBUTTONUP = 0x0202, WM_RBUTTONUP = 0x0205, WM_CONTEXTMENU = 0x007B;
    private const uint NIM_ADD = 0, NIM_MODIFY = 1, NIM_DELETE = 2, NIF_MESSAGE = 1, NIF_ICON = 2, NIF_TIP = 4;
    private const uint MF_STRING = 0, MF_SEPARATOR = 0x800, TPM_RETURNCMD = 0x100, TPM_RIGHTBUTTON = 0x2;
    private readonly HwndSource _source;
    private NOTIFYICONDATAW _data;
    private readonly List<(string Label, Action Action)> _menu;
    private readonly Action _onClick;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct NOTIFYICONDATAW
    {
        public int cbSize; public IntPtr hWnd; public uint uID; public uint uFlags; public uint uCallbackMessage; public IntPtr hIcon;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string szTip;
        public uint dwState; public uint dwStateMask;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string szInfo;
        public uint uVersion;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)] public string szInfoTitle;
        public uint dwInfoFlags; public Guid guidItem; public IntPtr hBalloonIcon;
    }

    [StructLayout(LayoutKind.Sequential)] private struct POINT { public int X, Y; }

    [DllImport("shell32.dll", CharSet = CharSet.Unicode)] private static extern bool Shell_NotifyIconW(uint msg, ref NOTIFYICONDATAW data);
    [DllImport("user32.dll")] private static extern IntPtr CreatePopupMenu();
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern bool AppendMenuW(IntPtr menu, uint flags, UIntPtr id, string? text);
    [DllImport("user32.dll")] private static extern int TrackPopupMenu(IntPtr menu, uint flags, int x, int y, int reserved, IntPtr hwnd, IntPtr rect);
    [DllImport("user32.dll")] private static extern bool DestroyMenu(IntPtr menu);
    [DllImport("user32.dll")] private static extern bool GetCursorPos(out POINT p);
    [DllImport("user32.dll")] private static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] private static extern IntPtr LoadIconW(IntPtr inst, IntPtr name);
    [DllImport("shell32.dll", CharSet = CharSet.Unicode)] private static extern uint ExtractIconExW(string path, int index, IntPtr large, out IntPtr small, uint count);
    [DllImport("user32.dll")] private static extern bool DestroyIcon(IntPtr icon);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern uint RegisterWindowMessageW(string name);
    private readonly uint _taskbarCreated = RegisterWindowMessageW("TaskbarCreated");
    private IntPtr _smallIcon;

    public TrayIconManager(string tooltip, Action onClick, List<(string Label, Action Action)> menu)
    {
        _onClick = onClick;
        _menu = menu;
        _source = new HwndSource(new HwndSourceParameters("SsyncTray") { Width = 0, Height = 0, WindowStyle = 0 });
        _source.AddHook(Hook);
        if (Environment.ProcessPath is string exe && ExtractIconExW(exe, 0, IntPtr.Zero, out var icon, 1) == 1)
            _smallIcon = icon;
        _data = new NOTIFYICONDATAW
        {
            cbSize = Marshal.SizeOf<NOTIFYICONDATAW>(), hWnd = _source.Handle, uID = 1, uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage = WM_APP_TRAY, hIcon = _smallIcon != IntPtr.Zero ? _smallIcon : LoadIconW(IntPtr.Zero, (IntPtr)32512), szTip = tooltip, szInfo = "", szInfoTitle = "",
        };
        Shell_NotifyIconW(NIM_ADD, ref _data);
    }

    public void SetTooltip(string text)
    {
        _data.szTip = text.Length > 127 ? text[..127] : text;
        Shell_NotifyIconW(NIM_MODIFY, ref _data);
    }

    private IntPtr Hook(IntPtr hwnd, int msg, IntPtr wParam, IntPtr lParam, ref bool handled)
    {
        if (_taskbarCreated != 0 && msg == _taskbarCreated) Shell_NotifyIconW(NIM_ADD, ref _data);
        if (msg != WM_APP_TRAY) return IntPtr.Zero;
        var ev = lParam.ToInt64() & 0xFFFF;
        if (ev == WM_LBUTTONUP) _onClick();
        else if (ev is WM_RBUTTONUP or WM_CONTEXTMENU) ShowMenu();
        handled = true;
        return IntPtr.Zero;
    }

    private void ShowMenu()
    {
        var menu = CreatePopupMenu();
        for (var i = 0; i < _menu.Count; i++)
            AppendMenuW(menu, _menu[i].Label == "-" ? MF_SEPARATOR : MF_STRING, (UIntPtr)(uint)(i + 1), _menu[i].Label == "-" ? null : _menu[i].Label);
        GetCursorPos(out var p);
        SetForegroundWindow(_source.Handle);
        var cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.X, p.Y, 0, _source.Handle, IntPtr.Zero);
        DestroyMenu(menu);
        if (cmd > 0) _menu[cmd - 1].Action();
    }

    public void Dispose()
    {
        Shell_NotifyIconW(NIM_DELETE, ref _data);
        if (_smallIcon != IntPtr.Zero) DestroyIcon(_smallIcon);
        _smallIcon = IntPtr.Zero;
        _source.RemoveHook(Hook);
        _source.Dispose();
    }
}
