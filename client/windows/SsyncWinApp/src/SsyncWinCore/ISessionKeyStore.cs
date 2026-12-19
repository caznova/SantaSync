namespace SsyncWinCore;

/// Persists the 32-byte vault session key for "Remember with Windows Hello".
public interface ISessionKeyStore
{
    bool HasKey { get; }
    void Save(ReadOnlySpan<byte> key);
    /// Returns a fresh buffer the caller must zero, or null when absent or any gate refuses.
    /// `reason` is shown in the OS user-presence prompt when release requires one.
    Task<byte[]?> LoadAsync(string reason);
    void Delete();
}
