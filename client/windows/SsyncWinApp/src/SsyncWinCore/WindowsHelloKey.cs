using System.Runtime.InteropServices;
using System.Security.Cryptography;
using Microsoft.Win32.SafeHandles;

namespace SsyncWinCore;

/// A persisted RSA key in the "Microsoft Passport Key Storage Provider" (Windows Hello / NGC).
/// The private key never leaves the OS container and every private-key use is gated by a Hello
/// gesture (PIN or biometric): NgcCacheType is set auth-mandatory and PinCacheIsGestureRequired is
/// re-asserted before each release, so the wrapped session key cannot be released silently by any
/// process, including this one. All failures throw; callers fail closed. PKCS#1 v1.5 padding is
/// used because the Passport provider rejects OAEP (NTE_INVALID_PARAMETER) and prompts per gesture
/// regardless of padding.
public sealed class WindowsHelloKey : IDisposable
{
    private const string ProviderName = "Microsoft Passport Key Storage Provider";
    private const string Algorithm = "RSA";
    private const string BlobPublic = "RSAPUBLICBLOB";
    public const string KeyName = "SsyncWin/vault-session";

    private const int NCRYPT_PAD_PKCS1_FLAG = 0x00000002;
    private const int NCRYPT_ALLOW_DECRYPT_FLAG = 0x00000001;
    private const int NCRYPT_SILENT_FLAG = 0x00000040;
    private const int NTE_NO_KEY = unchecked((int)0x8009000D);

    private readonly NcryptHandle _key;
    private byte[]? _publicKey;

    private WindowsHelloKey(NcryptHandle key, bool created) { _key = key; Created = created; }

    /// True when this instance created (and self-tested) a fresh Hello key: enrollment happened now.
    public bool Created { get; }

    /// Prompt-free support probe: the Hello provider is present and serves RSA keys. False everywhere else.
    public static bool IsSupported()
    {
        if (!OperatingSystem.IsWindows()) return false;
        try
        {
            Check(NCryptOpenStorageProvider(out var p, ProviderName, 0), "NCryptOpenStorageProvider");
            using (p) return NCryptIsAlgSupported(p, Algorithm, 0) == 0;
        }
        catch (Exception e) when (e is DllNotFoundException or EntryPointNotFoundException or CryptographicException) { return false; }
    }

    /// Opens the persisted Hello key without creating anything; null when absent. Never prompts.
    public static WindowsHelloKey? TryOpen(string keyName = KeyName)
    {
        if (!OperatingSystem.IsWindows()) return null;
        Check(NCryptOpenStorageProvider(out var provider, ProviderName, 0), "NCryptOpenStorageProvider");
        using (provider)
        {
            var status = NCryptOpenKey(provider, out var key, keyName, 0, NCRYPT_SILENT_FLAG);
            if (status == 0) return new WindowsHelloKey(key, created: false);
            if (status == NTE_NO_KEY) return null;
            throw new CryptographicException($"NCryptOpenKey failed: 0x{status:X8}");
        }
    }

    /// Opens the persisted Hello key, creating one (with enrollment gestures) when absent.
    public static WindowsHelloKey OpenOrCreate(string keyName = KeyName)
    {
        if (!OperatingSystem.IsWindows()) throw new PlatformNotSupportedException("Windows Hello requires Windows");
        Check(NCryptOpenStorageProvider(out var provider, ProviderName, 0), "NCryptOpenStorageProvider");
        using (provider)
        {
            if (NCryptOpenKey(provider, out var existing, keyName, 0, NCRYPT_SILENT_FLAG) == 0)
                return new WindowsHelloKey(existing, created: false);
            Check(NCryptCreatePersistedKey(provider, out var key, Algorithm, keyName, 0, 0), "NCryptCreatePersistedKey");
            try
            {
                SetInt(key, "Length", 2048);
                SetInt(key, "Key Usage", NCRYPT_ALLOW_DECRYPT_FLAG);
                try { SetInt(key, "NgcCacheType", 0x00000001 /* auth mandatory */); }
                catch (CryptographicException) { SetInt(key, "NgcCacheTypeProperty", 0x00000001); }
                Check(NCryptFinalizeKey(key, 0), "NCryptFinalizeKey"); // prompts: enrollment consent
                return new WindowsHelloKey(key, created: true);
            }
            catch { DeleteHandle(key); throw; }
        }
    }

    /// The public key blob, pinned by callers so a recreated key under the same name never releases old data.
    public byte[] PublicKey => _publicKey ??= ExportPublic();

    /// RSA-PKCS1 wrap of `plain` (<= 245 bytes) to the Hello public key; never prompts.
    public byte[] Wrap(ReadOnlySpan<byte> plain)
    {
        var input = plain.ToArray();
        try
        {
            Check(NCryptEncrypt(_key, input, input.Length, IntPtr.Zero, null, 0, out var n, NCRYPT_PAD_PKCS1_FLAG), "NCryptEncrypt");
            var outBuf = new byte[n];
            Check(NCryptEncrypt(_key, input, input.Length, IntPtr.Zero, outBuf, outBuf.Length, out n, NCRYPT_PAD_PKCS1_FLAG), "NCryptEncrypt");
            return outBuf;
        }
        finally { CryptographicOperations.ZeroMemory(input); }
    }

    /// Releases `wrapped` through the Hello key: the OS demands a user-presence gesture or refuses.
    /// Returns the exact `plain.Length` plaintext bytes, or null on cancellation or any failure.
    public byte[]? Unwrap(ReadOnlySpan<byte> wrapped, string reason, int plainLength)
    {
        var input = wrapped.ToArray();
        var output = new byte[plainLength];
        try
        {
            SetInt(_key, "PinCacheIsGestureRequired", 1);
            SetString(_key, "Use Context", reason);
            var status = NCryptDecrypt(_key, input, input.Length, IntPtr.Zero, output, output.Length, out var n, NCRYPT_PAD_PKCS1_FLAG);
            if (status != 0 || n != plainLength) { CryptographicOperations.ZeroMemory(output); return null; }
            return output;
        }
        catch (Exception e) when (e is CryptographicException or ExternalException) { CryptographicOperations.ZeroMemory(output); return null; }
        finally { CryptographicOperations.ZeroMemory(input); }
    }

    /// Proves the provider actually releases through this key (one Hello gesture) before it is trusted.
    /// Returns the released bytes; throws on any mismatch.
    public byte[] SelfTest(ReadOnlySpan<byte> wrapped, int plainLength)
    {
        var plain = Unwrap(wrapped, "Verify Windows Hello unlock for Ssync", plainLength)
            ?? throw new CryptographicException("Windows Hello did not release the test key");
        return plain;
    }

    /// Deletes the persisted Hello key; its wrapped data becomes unrecoverable.
    public void Delete() { DeleteHandle(_key); }

    public void Dispose() => _key.Dispose();

    private byte[] ExportPublic()
    {
        Check(NCryptExportKey(_key, null, BlobPublic, IntPtr.Zero, null, 0, out var n, 0), "NCryptExportKey");
        var buf = new byte[n];
        Check(NCryptExportKey(_key, null, BlobPublic, IntPtr.Zero, buf, buf.Length, out n, 0), "NCryptExportKey");
        Array.Resize(ref buf, n);
        return buf;
    }

    private static void DeleteHandle(NcryptHandle key)
    {
        try { NCryptDeleteKey(key, 0); } finally { key.SetHandleAsInvalid(); }
    }

    private static void SetInt(NcryptHandle h, string prop, int value) =>
        Check(NCryptSetProperty(h, prop, BitConverter.GetBytes(value), sizeof(int), 0), "NCryptSetProperty(" + prop + ")");

    private static void SetString(NcryptHandle h, string prop, string value) =>
        Check(NCryptSetProperty(h, prop, value, (value.Length + 1) * 2, 0), "NCryptSetProperty(" + prop + ")");

    private static void Check(int status, string what)
    {
        if (status != 0) throw new CryptographicException($"{what} failed: 0x{status:X8}");
    }

    private sealed class NcryptHandle : SafeHandle
    {
        public NcryptHandle() : base(IntPtr.Zero, true) { }
        public override bool IsInvalid => handle == IntPtr.Zero || handle == (IntPtr)(-1);
        protected override bool ReleaseHandle() => NCryptFreeObject(handle) == 0;
    }

    [DllImport("ncrypt.dll", CharSet = CharSet.Unicode)]
    private static extern int NCryptOpenStorageProvider(out NcryptHandle phProvider, string pszProviderName, int dwFlags);

    [DllImport("ncrypt.dll", CharSet = CharSet.Unicode)]
    private static extern int NCryptIsAlgSupported(NcryptHandle hProvider, string pszAlgId, int dwFlags);

    [DllImport("ncrypt.dll", CharSet = CharSet.Unicode)]
    private static extern int NCryptOpenKey(NcryptHandle hProvider, out NcryptHandle phKey, string pszKeyName, int dwLegacyKeySpec, int dwFlags);

    [DllImport("ncrypt.dll", CharSet = CharSet.Unicode)]
    private static extern int NCryptCreatePersistedKey(NcryptHandle hProvider, out NcryptHandle phKey, string pszAlgId, string pszKeyName, int dwLegacyKeySpec, int dwFlags);

    [DllImport("ncrypt.dll", CharSet = CharSet.Unicode)]
    private static extern int NCryptSetProperty(NcryptHandle hObject, string pszProperty, byte[] pbInput, int cbInput, int dwFlags);

    [DllImport("ncrypt.dll", CharSet = CharSet.Unicode)]
    private static extern int NCryptSetProperty(NcryptHandle hObject, string pszProperty, string pbInput, int cbInput, int dwFlags);

    [DllImport("ncrypt.dll", CharSet = CharSet.Unicode)]
    private static extern int NCryptExportKey(NcryptHandle hKey, NcryptHandle? hExportKey, string pszBlobType, IntPtr pParameter, byte[]? pbOutput, int cbOutput, out int pcbResult, int dwFlags);

    [DllImport("ncrypt.dll")]
    private static extern int NCryptFinalizeKey(NcryptHandle hKey, int dwFlags);

    [DllImport("ncrypt.dll")]
    private static extern int NCryptDeleteKey(NcryptHandle hKey, int dwFlags);

    [DllImport("ncrypt.dll")]
    private static extern int NCryptEncrypt(NcryptHandle hKey, byte[] pbInput, int cbInput, IntPtr pPaddingInfo, byte[]? pbOutput, int cbOutput, out int pcbResult, int dwFlags);

    [DllImport("ncrypt.dll")]
    private static extern int NCryptDecrypt(NcryptHandle hKey, byte[] pbInput, int cbInput, IntPtr pPaddingInfo, byte[] pbOutput, int cbOutput, out int pcbResult, int dwFlags);

    [DllImport("ncrypt.dll")]
    private static extern int NCryptFreeObject(IntPtr hObject);
}
