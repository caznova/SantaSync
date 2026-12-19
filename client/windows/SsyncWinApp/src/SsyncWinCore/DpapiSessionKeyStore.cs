using System.Runtime.InteropServices;
using System.Security.Cryptography;

namespace SsyncWinCore;

/// Persists the 32-byte vault session key for "Remember with Windows Hello".
///
/// Release is gated by a native Windows Hello key (RSA in the Microsoft Passport key storage provider):
/// the key bytes only leave this store through NCryptDecrypt on that key, which the OS refuses without a
/// Hello gesture (PIN or biometric). DPAPI (current user, CRYPTPROTECT_UI_FORBIDDEN) wraps the Hello-wrapped
/// blob with per-device random entropy as a fail-closed at-rest layer: any DPAPI, Hello or IO failure yields
/// null, never a key. The Hello public key is pinned inside the blob so a recreated key under the same name
/// can never release old data. Files are written through link-safe paths in an owner-only directory.
public sealed class DpapiSessionKeyStore(string directory, string keyName = WindowsHelloKey.KeyName) : ISessionKeyStore
{
    public const int KeyLength = 32;
    private const int CRYPTPROTECT_UI_FORBIDDEN = 0x1;
    private string BlobPath => Path.Combine(directory, "session.dpapi");
    private string EntropyPath => Path.Combine(directory, "session.entropy");

    public bool HasKey => PrivateFile.Exists(BlobPath) && PrivateFile.Exists(EntropyPath);

    public void Save(ReadOnlySpan<byte> key)
    {
        if (key.Length != KeyLength) throw new ArgumentException("session key must be 32 bytes");
        if (!OperatingSystem.IsWindows()) throw new PlatformNotSupportedException("Windows Hello requires Windows");
        PrivateDirectory.Ensure(directory);
        using var hello = WindowsHelloKey.OpenOrCreate(keyName); // refuses enrollment before anything is written
        if (!PrivateFile.Exists(EntropyPath)) PrivateFile.Write(EntropyPath, RandomNumberGenerator.GetBytes(32));
        var entropy = PrivateFile.Read(EntropyPath);
        byte[]? plain = null;
        try
        {
            var wrapped = hello.Wrap(key);
            if (hello.Created)
            {
                plain = hello.SelfTest(wrapped, KeyLength); // proves Hello-gated release works before the key is trusted
                if (!CryptographicOperations.FixedTimeEquals(plain, key)) throw new CryptographicException("Windows Hello round-trip mismatch");
            }
            var blob = Protect(Pack(hello.PublicKey, wrapped), entropy, true);
            var tmp = BlobPath + ".new";
            PrivateFile.Write(tmp, blob);
            File.Move(tmp, BlobPath, true);
        }
        catch
        {
            if (hello.Created) try { hello.Delete(); } catch (Exception) { }
            throw;
        }
        finally { if (plain != null) CryptographicOperations.ZeroMemory(plain); }
    }

    /// Returns a fresh buffer the caller must zero, or null when absent or any gate (DPAPI, Hello key, gesture,
    /// pinned public key) refuses or fails. Never a stale or partially released key.
    public Task<byte[]?> LoadAsync(string reason) => Task.FromResult(Load(reason));

    private byte[]? Load(string reason)
    {
        if (!HasKey) return null;
        try
        {
            var packed = Protect(PrivateFile.Read(BlobPath), PrivateFile.Read(EntropyPath), false);
            var (pinned, wrapped) = Unpack(packed);
            using var hello = WindowsHelloKey.TryOpen(keyName); // never creates a key here
            if (hello == null) return null;
            if (!CryptographicOperations.FixedTimeEquals(hello.PublicKey, pinned)) return null; // recreated key → no release
            return hello.Unwrap(wrapped, reason, KeyLength);
        }
        catch (Exception e) when (e is CryptographicException or IOException or UnauthorizedAccessException or PlatformNotSupportedException) { return null; }
    }

    /// Wipes and deletes the blob, entropy and the Hello key; losing any one alone already makes the key unrecoverable.
    public void Delete()
    {
        if (OperatingSystem.IsWindows())
        {
            try { WindowsHelloKey.TryOpen(keyName)?.Delete(); }
            catch (Exception) { } // blob wipe below still makes the wrapped key unrecoverable; LockedMark fails closed regardless
        }
        Exception? first = null;
        foreach (var path in new[] { EntropyPath, BlobPath, BlobPath + ".new" })
        {
            try { PrivateFile.WipeAndDelete(path); }
            catch (Exception e) when (e is IOException or UnauthorizedAccessException) { first ??= e; }
        }
        if (first != null) throw first;
    }

    private static byte[] Pack(byte[] publicKey, byte[] wrapped)
    {
        var packed = new byte[2 + publicKey.Length + wrapped.Length];
        BitConverter.TryWriteBytes(packed, (ushort)publicKey.Length);
        publicKey.CopyTo(packed, 2);
        wrapped.CopyTo(packed, 2 + publicKey.Length);
        return packed;
    }

    private static (byte[] Pinned, byte[] Wrapped) Unpack(byte[] packed)
    {
        if (packed.Length < 2 + 32) throw new CryptographicException("short session blob");
        var pubLen = BitConverter.ToUInt16(packed, 0);
        if (pubLen == 0 || packed.Length < 2 + pubLen) throw new CryptographicException("bad session blob");
        var pinned = packed.AsSpan(2, pubLen).ToArray();
        var wrapped = packed.AsSpan(2 + pubLen).ToArray();
        return (pinned, wrapped);
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct DATA_BLOB
    {
        public int cbData;
        public IntPtr pbData;
    }

    [DllImport("crypt32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CryptProtectData(ref DATA_BLOB pDataIn, string? szDataDescr, ref DATA_BLOB pOptionalEntropy, IntPtr pvReserved, IntPtr pPromptStruct, int dwFlags, out DATA_BLOB pDataOut);

    [DllImport("crypt32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CryptUnprotectData(ref DATA_BLOB pDataIn, IntPtr ppszDataDescr, ref DATA_BLOB pOptionalEntropy, IntPtr pvReserved, IntPtr pPromptStruct, int dwFlags, out DATA_BLOB pDataOut);

    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr hMem);

    private static unsafe byte[] Protect(ReadOnlySpan<byte> input, byte[] entropy, bool protect)
    {
        if (!OperatingSystem.IsWindows()) throw new PlatformNotSupportedException("DPAPI requires Windows");
        fixed (byte* pIn = input)
        fixed (byte* pEnt = entropy)
        {
            var inBlob = new DATA_BLOB { cbData = input.Length, pbData = (IntPtr)pIn };
            var entBlob = new DATA_BLOB { cbData = entropy.Length, pbData = (IntPtr)pEnt };
            var ok = protect
                ? CryptProtectData(ref inBlob, "ssync", ref entBlob, IntPtr.Zero, IntPtr.Zero, CRYPTPROTECT_UI_FORBIDDEN, out var outBlob)
                : CryptUnprotectData(ref inBlob, IntPtr.Zero, ref entBlob, IntPtr.Zero, IntPtr.Zero, CRYPTPROTECT_UI_FORBIDDEN, out outBlob);
            if (!ok) throw new CryptographicException(Marshal.GetLastPInvokeError());
            var src = new Span<byte>((void*)outBlob.pbData, outBlob.cbData);
            try { return src.ToArray(); }
            finally { src.Clear(); LocalFree(outBlob.pbData); }
        }
    }
}
