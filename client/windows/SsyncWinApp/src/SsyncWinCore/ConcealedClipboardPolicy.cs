using System.Security.Cryptography;
using System.Text;

namespace SsyncWinCore;

/// Tracks a concealed clipboard write by hash only, and decides when to clear it (60 s, sheet close, lock, exit)
/// — never clearing something the user copied afterwards.
public sealed class ConcealedClipboardPolicy
{
    public static readonly TimeSpan Lifetime = TimeSpan.FromSeconds(60);
    private byte[]? _hash;
    private DateTimeOffset _armedAt;

    public bool IsArmed => _hash != null;

    public void Arm(string value, DateTimeOffset now)
    {
        _hash = SHA256.HashData(Encoding.UTF8.GetBytes(value));
        _armedAt = now;
    }

    public bool IsExpired(DateTimeOffset now) => _hash != null && now - _armedAt >= Lifetime;

    /// True when the clipboard still holds our value and should be cleared now; disarms either way.
    public bool ShouldClear(string? currentClipboardText)
    {
        if (_hash == null) return false;
        var ours = currentClipboardText != null && CryptographicOperations.FixedTimeEquals(_hash, SHA256.HashData(Encoding.UTF8.GetBytes(currentClipboardText)));
        _hash = null;
        return ours;
    }
}
