using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Interop;
using SsyncWinCore;

namespace SsyncWinApp.Platform;

public static class Win32Security
{
    private const uint WDA_NONE = 0x0, WDA_MONITOR = 0x1, WDA_EXCLUDEFROMCAPTURE = 0x11;
    private const uint SEM_FAILCRITICALERRORS = 0x1, SEM_NOGPFAULTERRORBOX = 0x2, SEM_NOOPENFILEERRORBOX = 0x8000;
    private const uint WER_FAULT_REPORTING_NO_UI = 0x20, WER_FAULT_REPORTING_DISABLE_SNAPSHOT_CRASH = 0x80;

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetWindowDisplayAffinity(IntPtr hwnd, uint affinity);
    [DllImport("kernel32.dll")] private static extern uint SetErrorMode(uint mode);
    [DllImport("kernel32.dll")] private static extern int WerSetFlags(uint flags);

    /// Call first in App startup: no error dialogs, no WER UI and no snapshot crash dumps of decrypted memory.
    public static void HardenProcess()
    {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
        _ = WerSetFlags(WER_FAULT_REPORTING_NO_UI | WER_FAULT_REPORTING_DISABLE_SNAPSHOT_CRASH); // best effort: WER may be off
    }

    /// Owner-only protected DACL for the app data directory; throws (fail closed) if it cannot be applied.
    public static void ProtectDataDirectory(string path) => PrivateDirectory.Ensure(path);

    /// Excludes the window from screen capture and Windows Recall snapshots.
    public static void ApplyCaptureShield(Window w, bool enabled)
    {
        void Apply()
        {
            var hwnd = new WindowInteropHelper(w).Handle;
            if (hwnd == IntPtr.Zero) return;
            // Pre-2004 Windows rejects EXCLUDEFROMCAPTURE; MONITOR still blacks the window out of captures.
            if (!SetWindowDisplayAffinity(hwnd, enabled ? WDA_EXCLUDEFROMCAPTURE : WDA_NONE) && enabled)
                SetWindowDisplayAffinity(hwnd, WDA_MONITOR);
        }
        if (new WindowInteropHelper(w).Handle != IntPtr.Zero) Apply();
        else w.SourceInitialized += (_, _) => Apply();
    }
}
