namespace SsyncWinCore;

public enum LockReason { Idle, Sleep, ScreenLock, Exit, Manual }

/// Decides when to lock from OS signals; the platform layer feeds it, the view model acts on LockRequested.
public sealed class AutoLockController(AppPreferences prefs)
{
    public event Action<LockReason>? LockRequested;
    public bool IsUnlocked { get; set; }

    public void OnIdle(TimeSpan idle)
    {
        var minutes = prefs.IdleTimeoutMinutes;
        if (minutes > 0 && idle >= TimeSpan.FromMinutes(minutes)) Fire(LockReason.Idle);
    }

    public void OnSleep() { if (prefs.LockOnSleep) Fire(LockReason.Sleep); }
    public void OnScreenLock() { if (prefs.LockOnScreenLock) Fire(LockReason.ScreenLock); }
    public void OnExit() => Fire(LockReason.Exit);

    private void Fire(LockReason r)
    {
        if (!IsUnlocked && r != LockReason.Exit) return;
        IsUnlocked = false;
        LockRequested?.Invoke(r);
    }
}
