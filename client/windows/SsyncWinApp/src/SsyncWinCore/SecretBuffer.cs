using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Cryptography;
using System.Security.Principal;

namespace SsyncWinCore;

/// Pinned secret bytes, best-effort VirtualLock'ed out of the pagefile; zeroed then unlocked on Dispose.
public sealed class SecretBuffer : IDisposable
{
    private readonly byte[] _buf;
    private readonly bool _locked;
    private bool _disposed;

    public SecretBuffer(int length)
    {
        _buf = GC.AllocateArray<byte>(length, pinned: true);
        _locked = length > 0 && OperatingSystem.IsWindows() && VirtualLock(Ptr, (UIntPtr)length);
    }

    public bool IsPageLocked => _locked;
    public Span<byte> Span => _disposed ? throw new ObjectDisposedException(nameof(SecretBuffer)) : _buf;
    public ReadOnlyMemory<byte> Memory => _disposed ? throw new ObjectDisposedException(nameof(SecretBuffer)) : _buf;
    private IntPtr Ptr => Marshal.UnsafeAddrOfPinnedArrayElement(_buf, 0);

    public void Dispose()
    {
        if (_disposed) return;
        _disposed = true;
        CryptographicOperations.ZeroMemory(_buf);
        if (_locked) VirtualUnlock(Ptr, (UIntPtr)_buf.Length);
    }

    [DllImport("kernel32.dll")] private static extern bool VirtualLock(IntPtr addr, UIntPtr size);
    [DllImport("kernel32.dll")] private static extern bool VirtualUnlock(IntPtr addr, UIntPtr size);
}

public static class PrivateDirectory
{
    /// Creates `path` owner-only and fails closed: links are refused; an existing Windows directory must be owned by
    /// the current user's SID and gets a protected DACL (inheritance cut) granting only that SID, so no guest or other
    /// account ever gets access; elsewhere mode 0700. Throws if any check or ACL application fails.
    public static void Ensure(string path)
    {
        var dir = new DirectoryInfo(path);
        if (dir.LinkTarget != null) throw new UnauthorizedAccessException("refusing a linked directory");
        if (OperatingSystem.IsWindows())
        {
            var sid = WindowsIdentity.GetCurrent().User ?? throw new UnauthorizedAccessException("no user SID");
            if (dir.Exists && !sid.Equals(new DirectorySecurity(path, AccessControlSections.Owner).GetOwner(typeof(SecurityIdentifier))))
                throw new UnauthorizedAccessException("refusing a foreign-owned directory");
            var sec = new DirectorySecurity();
            sec.SetOwner(sid);
            sec.SetAccessRuleProtection(isProtected: true, preserveInheritance: false);
            sec.AddAccessRule(new FileSystemAccessRule(sid, FileSystemRights.FullControl,
                InheritanceFlags.ContainerInherit | InheritanceFlags.ObjectInherit, PropagationFlags.None, AccessControlType.Allow));
            if (!dir.Exists) dir.Create(sec);
            else dir.SetAccessControl(sec);
            return;
        }
        Directory.CreateDirectory(path, UnixFileMode.UserRead | UnixFileMode.UserWrite | UnixFileMode.UserExecute);
        File.SetUnixFileMode(path, UnixFileMode.UserRead | UnixFileMode.UserWrite | UnixFileMode.UserExecute);
    }
}

public static class PrivateFile
{
    /// True when the file exists and is not a link, so secrets never land behind a planted reparse point.
    public static bool Exists(string path) => File.Exists(path) && new FileInfo(path).LinkTarget == null;

    private static void Check(string path)
    {
        if (File.Exists(path) && new FileInfo(path).LinkTarget != null) throw new IOException("refusing a linked file");
    }

    public static void Write(string path, ReadOnlySpan<byte> data)
    {
        Check(path);
        using var s = new FileStream(path, FileMode.Create, FileAccess.Write, FileShare.None);
        s.Write(data);
    }

    public static byte[] Read(string path) { Check(path); return File.ReadAllBytes(path); }

    /// Zeros the content in place, then deletes. A link is only unlinked, never written through.
    public static void WipeAndDelete(string path)
    {
        if (!File.Exists(path)) return;
        if (new FileInfo(path).LinkTarget != null) { File.Delete(path); return; }
        Write(path, new byte[new FileInfo(path).Length]);
        File.Delete(path);
    }
    // ponytail: check-then-open races (swap to a link between Check and open) need FILE_FLAG_OPEN_REPARSE_POINT + handle verification; same-user attacker only.
}
