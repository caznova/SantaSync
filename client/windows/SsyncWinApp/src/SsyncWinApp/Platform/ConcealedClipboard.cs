using System.IO;
using System.Runtime.InteropServices;
using System.Windows.Threading;
using SsyncWinCore;

namespace SsyncWinApp.Platform;

/// Copies secrets with the formats that keep them out of clipboard history, cloud clipboard and monitors.
public static class ConcealedClipboard
{
    private static readonly ConcealedClipboardPolicy Policy = new();
    private static DispatcherTimer? _timer;

    [DllImport("user32.dll")] private static extern bool OpenClipboard(IntPtr owner);
    [DllImport("user32.dll")] private static extern bool CloseClipboard();
    [DllImport("user32.dll")] private static extern bool EmptyClipboard();
    [DllImport("user32.dll")] private static extern IntPtr SetClipboardData(uint format, IntPtr mem);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern uint RegisterClipboardFormatW(string name);
    [DllImport("kernel32.dll")] private static extern IntPtr GlobalAlloc(uint flags, UIntPtr bytes);
    [DllImport("kernel32.dll")] private static extern IntPtr GlobalLock(IntPtr mem);
    [DllImport("kernel32.dll")] private static extern bool GlobalUnlock(IntPtr mem);
    private const uint CF_UNICODETEXT = 13, GMEM_MOVEABLE = 0x2;

    [DllImport("kernel32.dll")] private static extern IntPtr GlobalFree(IntPtr mem);

    /// Hands `bytes` to the clipboard; frees the allocation itself if the clipboard refuses it.
    private static bool Put(uint format, ReadOnlySpan<byte> bytes)
    {
        if (format == 0) return false;
        var h = GlobalAlloc(GMEM_MOVEABLE, (UIntPtr)bytes.Length);
        if (h == IntPtr.Zero) return false;
        var p = GlobalLock(h);
        if (p == IntPtr.Zero) { GlobalFree(h); return false; }
        unsafe { bytes.CopyTo(new Span<byte>((void*)p, bytes.Length)); }
        GlobalUnlock(h);
        if (SetClipboardData(format, h) != IntPtr.Zero) return true;
        var lp = GlobalLock(h);
        if (lp != IntPtr.Zero)
        {
            unsafe { new Span<byte>((void*)lp, bytes.Length).Clear(); }
            GlobalUnlock(h);
        }
        GlobalFree(h);
        return false;
    }

    /// Fails closed: the secret stays on the clipboard only if all three privacy formats were set with it.
    public static bool SetSecret(string text)
    {
        if (!OpenClipboard(IntPtr.Zero)) return false;
        var ok = false;
        using var utf16 = new SecretBuffer((text.Length + 1) * 2);
        System.Text.Encoding.Unicode.GetBytes(text, utf16.Span);
        try
        {
            EmptyClipboard();
            Span<byte> zero = stackalloc byte[4];
            ok = Put(RegisterClipboardFormatW("ExcludeClipboardContentFromMonitorProcessing"), zero[..1])
                && Put(RegisterClipboardFormatW("CanIncludeInClipboardHistory"), zero)
                && Put(RegisterClipboardFormatW("CanUploadToCloudClipboard"), zero)
                && Put(CF_UNICODETEXT, utf16.Span);
            if (!ok) EmptyClipboard();
        }
        finally { CloseClipboard(); }
        if (!ok) return false;
        Policy.Arm(text, DateTimeOffset.UtcNow);
        _timer?.Stop();
        _timer = new DispatcherTimer { Interval = ConcealedClipboardPolicy.Lifetime };
        _timer.Tick += (_, _) => ClearIfOurs();
        _timer.Start();
        return true;
    }

    /// Called on timeout, sheet close, lock and exit. Leaves anything the user copied since untouched.
    public static void ClearIfOurs()
    {
        _timer?.Stop();
        if (!Policy.IsArmed) return;
        string? current = null;
        try { current = System.Windows.Clipboard.ContainsText() ? System.Windows.Clipboard.GetText() : null; }
        catch (COMException) { }
        catch (ExternalException) { }
        if (Policy.ShouldClear(current) && OpenClipboard(IntPtr.Zero))
        {
            EmptyClipboard();
            CloseClipboard();
        }
    }
}
